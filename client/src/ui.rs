//! The browser window: the remote page fills a pixel surface, and keyboard and pointer input goes back to it.
//!
//! When the server agrees over the NOW-BROWSER channel, the window draws the tab strip and toolbar itself, as a layer
//! above the remote desktop, which is then the page alone. Otherwise the server draws them into the remote desktop,
//! and the window only shows the session. A status line floats over it while it is not connected, and the questions
//! pages ask float over the page in a card when the server hands them over, as do the status text, the find bar, the
//! downloads and the history menus.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_client::rdp::{RdpInputEvent, RdpInputSender};
use ironrdp_input::{Database, MouseButton as RdpButton, MousePosition, Operation, WheelRotations};
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use now_browser_pdu::{NowBrowserTabCommand as Command, NowBrowserTabCommandMsg};
use rustolonia::pixel_surface::{
    Cursor, Interpolation, MouseButton, PixelFormat, Placement, PointerInput, PointerKind, SurfaceMetrics,
};
use rustolonia::{
    AppScope, Border, Button, Color, Dock, DockPanel, Paint, Panel, PixelSurface, SurfaceInput, TextBlock,
    TextWrapping, Thickness, VerticalAlignment, Window, WindowState,
};
use smallvec::SmallVec;

use crate::chrome::{
    Chrome, ChromeAction, KeyOutcome, Mode, PointerResult, ShellState, TabMenu, TabSnapshot, chrome_key_from_input,
};
use crate::keymap;
use crate::launch::{Host, Layout, ServerTarget};
use crate::now;
use crate::omnibox;
use crate::overlays::{
    BOOKMARKS_BAR_HEIGHT, MenuCommand, OverlayEvent, Overlays, PanelKind, ProfileRowInfo, SettingsScope,
};
use crate::panels::{
    BROWSER_FULLSCREEN_HINT, Corner, CrashedTabCard, CredSaveCard, DownloadPanelAction, DownloadsPanel,
    ExternalHandoffCard, FindBar,
    FindEvent, FullscreenHint, HistoryMenu, IndicatorBadge, NotificationToast, PageContextMenu, StatusBubble,
    history_entries, indicator_summary, is_safe_handoff_url, launch_handoff_url,
};
use crate::prompts::{self, Card, Choice, PermissionPersistence, Pick, Prompts, Typed};
use crate::session::{self, DriveAccess, Event, Pointer};
use crate::settings::{Settings, StartupBehavior, ThemeMode, WindowBounds};
use crate::storage::{
    BookmarksStore, ClearScope, DownloadsStore, HistoryStore, SavedTab, SessionStore, SitePermissionDecision,
    SitePrefsStore, canonical_origin, clear_profile_data,
};
use devolutions_browser_chrome::Theme;

/// The layers of the surface: the desktop, the chrome above it, and the server's pointer drawn over the desktop.
const DESKTOP: usize = 0;
const CHROME: usize = 1;
const POINTER: usize = 2;
/// How long a window size must hold before the desktop follows it, so a drag resizes once.
const RESIZE_SETTLE: Duration = Duration::from_millis(300);
/// How long after connecting the window waits for the server to take its chrome before showing the server's.
const CHROME_WAIT: Duration = Duration::from_secs(5);
/// How often the chrome's loading indicators step.
const CHROME_FRAME: Duration = Duration::from_millis(33);
/// How long the note that a page went fullscreen shows, as Chrome shows it.
const FULLSCREEN_HINT: Duration = Duration::from_secs(4);
/// Maximum time to pause overwriting `session.json` while startup/restored tabs are opening on the server.
const STARTUP_SETTLE: Duration = Duration::from_secs(15);
/// Window during which a stale zoom echo after an automatic per-origin `SET_ZOOM` is ignored.
const AUTO_ZOOM_SETTLE: Duration = Duration::from_secs(5);

/// Space reserved at the top-right of the tab strip on Windows for the 4 drawn caption buttons
/// (Fullscreen, Minimize, Maximize, Close) in DIPs.
#[cfg(windows)]
const CAPTION_INSET_DIPS: f64 = 186.0;
/// Height of the integrated tab strip titlebar area on Windows (DIPs).
#[cfg(windows)]
const TITLEBAR_HEIGHT_DIPS: f64 = 38.0;

/// Messages to the UI thread.
enum Message {
    Session(Event),
    Ready {
        input: RdpInputSender,
        joined_existing: bool,
    },
    Failed(String),
    /// What the server says on the NOW-BROWSER channel.
    Browser(now::Update),
    /// The server did not take the chrome in time for this wait generation.
    ChromeTimeout(u64),
    /// Time for the chrome's next frame.
    Tick,
    /// Time to hide the fullscreen note this many notes ago.
    HideHint(u64),
    /// Puts the window in this state, which resizes it and so must not hold the window's state.
    WindowState(WindowState),
    /// Re-evaluates the OS light/dark theme after `actual_theme_variant` changes.
    SystemThemeChanged,
    /// Closes the window outside the window-state lock (for closing the last tab).
    CloseWindow,
    /// Native OS file/folder/save picker completed for a `NOW_BROWSER_PICKER_REQ_MSG`.
    PickerDone {
        picker_id: u32,
        kind: PickerDoneKind,
        paths: Option<Vec<PathBuf>>,
    },
    /// User decided on a `NOW_BROWSER_CRED_SAVE_REQ_MSG` card.
    CredSaveDecision {
        request: now_browser_pdu::NowBrowserCredSaveReqMsg,
        decision: now_browser_pdu::NowBrowserDecision,
        never: bool,
    },
    /// Applies clipboard text fetched asynchronously for the address bar on non-Windows platforms.
    #[cfg(not(windows))]
    PasteAddress {
        text: String,
        go: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerDoneKind {
    Open,
    Folder,
    Save,
}

/// How the window starts.
#[derive(Clone, Copy)]
pub struct Options {
    /// Share the device's location with the session.
    pub share_location: bool,
    /// Which local drives to redirect (all drives for local profiles, restricted `DL` sink only for `--connect`).
    pub drive_access: DriveAccess,
    /// Offer to draw the chrome in the window.
    pub client_chrome: bool,
    /// Offer to show the questions pages ask in the window.
    pub client_prompts: bool,
}

/// Profile identity, paths, and saved window bounds for this window.
#[derive(Clone)]
pub struct ProfileContext {
    pub layout: Layout,
    pub profile_name: String,
    pub profile_dir: Option<PathBuf>,
    pub guest: bool,
    /// `Some(addr)` when connected to an externally managed server via `--connect`.
    pub remote_addr: Option<String>,
    pub server_target: ServerTarget,
    pub window_bounds: WindowBounds,
}

impl ProfileContext {
    pub fn is_remote(&self) -> bool {
        self.remote_addr.is_some()
    }
}

/// Whether this window spawned a local server (which already received `--url`) or connected to an external one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupMode {
    Local,
    Remote,
}

/// One tab to restore on startup, including its pinned and muted flags.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RestoredTab {
    url: String,
    pinned: bool,
    muted: bool,
}

impl RestoredTab {
    fn plain(url: String) -> Self {
        Self {
            url,
            pinned: false,
            muted: false,
        }
    }
}

/// Startup tab restoration/homepage plan and settling guard to avoid clobbering `session.json` before tabs open.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StartupPlan {
    None,
    /// Local newly spawned server already opened tab 0 via `--url`; open remaining tabs and apply tab metadata.
    LocalRestore {
        tabs: Vec<RestoredTab>,
        active_index: usize,
    },
    /// External/ephemeral server (`--connect`): if it starts on a single blank tab, navigate it and open the rest.
    RemoteInitialTabs {
        tabs: Vec<RestoredTab>,
        active_index: usize,
    },
    /// Waiting for requested startup tabs to appear so `session.json` is not truncated to an intermediate state,
    /// then restoring pinned/muted flags and the previously active tab.
    Settling {
        tabs: Vec<RestoredTab>,
        active_index: usize,
        until: Instant,
    },
    /// Pauses overwriting `session.json` (e.g. when a remote container booted with a non-blank landing page or
    /// timed out while restoring) until the user explicitly navigates or changes tabs.
    AwaitingUserActivity,
}

impl StartupPlan {
    fn is_active(&self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Per-tab origin and zoom tracking for client-side per-origin zoom persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TabZoomState {
    origin: String,
    /// `(target_zoom, previous_zoom, deadline)` while an automatic per-origin `SET_ZOOM` is in flight.
    pending_auto: Option<(u16, u16, Instant)>,
    last_zoom: u16,
}

/// Outcome of reconciling a tab's URL and zoom update against [`SitePrefsStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZoomAction {
    None,
    Apply(u16),
    Persist,
}

thread_local! {
    /// The window's chrome, which lives on the UI thread like the toolkit it draws with.
    static WINDOW_CHROME: RefCell<Option<WindowChrome>> = const { RefCell::new(None) };
}

/// The chrome, the window whose title follows it, and what the window shows over the page.
struct WindowChrome {
    chrome: Chrome,
    window: Option<Window>,
    scope: AppScope,
    #[cfg(windows)]
    clipboard_host: Option<crate::devices::ClipboardHost>,
    title: String,
    profile: ProfileContext,
    settings: Settings,
    bookmarks: BookmarksStore,
    history_store: HistoryStore,
    downloads_store: DownloadsStore,
    session_store: SessionStore,
    site_prefs: SitePrefsStore,
    credentials: crate::credentials::CredentialStore,
    client_certs: crate::credentials::ClientCertHost,
    /// Pending startup tab restoration / homepage navigation, plus settling guard.
    startup_plan: StartupPlan,
    /// Whether this window joined an already-running local server with live tabs.
    joined_existing: bool,
    /// Last recorded `(url, title)` per tab, to avoid duplicate history entries.
    last_recorded: BTreeMap<u32, (String, String)>,
    /// Last seen origin and zoom percentage per tab, for per-origin zoom restore and saving.
    tab_zoom: BTreeMap<u32, TabZoomState>,
    /// Last seen wire state per download ID in the current session, preventing duplicate history records on reconnect.
    seen_downloads: BTreeMap<u32, now_browser_pdu::NowBrowserDownloadState>,
    /// Original typed address text saved before cycling omnibox suggestions with Up/Down.
    omnibox_typed: Option<String>,
    overlays: Overlays,
    prompts: Prompts,
    card: Option<Card>,
    /// What the server leaves to the window.
    granted: now::Granted,
    /// Each tab's status text.
    status: BTreeMap<u32, String>,
    /// Each tab's active media/sensor indicators and origin display name.
    indicators: BTreeMap<u32, (now_browser_pdu::NowBrowserIndicators, String)>,
    indicator_badge: IndicatorBadge,
    page_context_menu: PageContextMenu,
    external_handoff: ExternalHandoffCard,
    cred_save_card: CredSaveCard,
    notification_toast: NotificationToast,
    crashed_tab: CrashedTabCard,
    /// Last appearance tuple `(dark, reduced_motion, contrast)` sent over `NOW_BROWSER_ENV_UPDATE_MSG`.
    last_sent_appearance: Option<(bool, bool, now_browser_pdu::NowBrowserContrast)>,
    /// Pending site-permissions query `(request_id, base_connection_summary)` opened from the lock icon.
    site_permissions_request: Option<(u32, String)>,
    /// Latest omnibox query `(request_id, text)` sent to the server.
    omnibox_request: Option<(u32, String)>,
    /// Client-owned open/save file streams backing DVC file picker transfers.
    picker_host: crate::picker::PickerTransferHost,
    /// Receives server-pushed downloads over `NOW_BROWSER_TRANSFER_PUSH_MSG`.
    push_downloads: crate::picker::PushDownloadHost,
    /// Currently open native OS picker request ID, if any.
    active_picker: Option<u32>,
    /// Active per-tab media session snapshots reported by the server.
    media_sessions: BTreeMap<u32, now_browser_pdu::NowBrowserMediaSessionMsg>,
    bubble: StatusBubble,
    find: FindBar,
    downloads: crate::panels::Downloads,
    downloads_panel: DownloadsPanel,
    /// Holds the find bar and the downloads.
    corner: Corner,
    history: HistoryMenu,
    /// The history request awaiting its answer, and the button whose menu it fills.
    history_request: Option<(u32, devolutions_browser_chrome::HistoryButton)>,
    last_request: u32,
    tab_menu: HistoryMenu,
    /// The tab whose menu is open.
    tab_menu_target: Option<TabMenu>,
    /// Right-click context menu for the address bar (Cut / Copy / Paste / Paste and go / Select all).
    address_menu: HistoryMenu,
    /// The connection of the active tab's page, shown from the lock or information icon.
    site_info: HistoryMenu,
    hint: FullscreenHint,
    /// The tab whose page is fullscreen, and the window state to go back to.
    fullscreen: Option<(u32, WindowState)>,
    /// The window state before user-triggered F11 browser fullscreen.
    browser_fullscreen: Option<WindowState>,
    /// Counts fullscreen notes, so a timer hides only its own.
    hints: u64,
    /// Last left-click on the empty tab strip, for double-click -> Maximize/Restore.
    last_strip_click: Option<(Instant, f64, f64)>,
}

impl WindowChrome {
    fn copy_address_text(&self, text: String) {
        #[cfg(windows)]
        if let Err(error) = crate::clip::set_text(&text) {
            tracing::warn!(%error, "Could not copy address text");
        }
        #[cfg(not(windows))]
        if let Some(frame) = self.window.as_ref()
            && let Ok(op) = self.scope.clipboard_set_text(frame, text)
        {
            let _ = self.scope.spawn_local(async move {
                if let Err(error) = op.await {
                    tracing::warn!(%error, "Could not copy address text");
                }
            });
        }
    }

    fn apply_address_paste(&mut self, state: &State, text: &str, go: bool) -> rustolonia::Result<()> {
        if go {
            if let Some(resolved) = omnibox::resolve_input(text, &self.settings) {
                self.overlays.omnibox.hide()?;
                self.omnibox_typed = None;
                self.chrome.blur();
                let commands: Vec<_> = self.chrome.open_url_command(resolved).into_iter().collect();
                note_user_tab_activity(&mut self.startup_plan, &commands);
                state.send_commands(commands);
            }
        } else {
            self.chrome.paste(text);
            state.refresh_omnibox(self)?;
        }
        Ok(())
    }

    fn request_address_paste(&mut self, state: &State, go: bool) -> rustolonia::Result<()> {
        #[cfg(windows)]
        if let Some(text) = crate::clip::text() {
            self.apply_address_paste(state, &text, go)?;
        }
        #[cfg(not(windows))]
        if let Some(frame) = self.window.as_ref()
            && let Some(messages) = state.messages.clone()
            && let Ok(op) = self.scope.clipboard_get_text(frame)
        {
            let _ = self.scope.spawn_local(async move {
                match op.await {
                    Ok(Some(text)) if !text.is_empty() => {
                        let _ = messages.send(Message::PasteAddress { text, go });
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error, "Could not read clipboard text");
                    }
                }
            });
        }
        Ok(())
    }
}

/// Resolves the active light/dark theme from user settings and the window's live OS theme variant.
fn resolve_theme(mode: ThemeMode, window: Option<&Window>) -> Theme {
    match mode {
        ThemeMode::Light => Theme::Light,
        ThemeMode::Dark => Theme::Dark,
        ThemeMode::System => {
            let dark = window
                .and_then(|w| w.actual_theme_variant().ok().flatten())
                .is_some_and(|variant| variant.eq_ignore_ascii_case("Dark"));
            if dark { Theme::Dark } else { Theme::Light }
        }
    }
}

/// Sets the native Win32 window title directly so Taskbar / Alt+Tab show the title while
/// Avalonia's `Window.Title` stays empty (preventing drawn title text from overlapping the tab strip).
#[cfg(windows)]
fn set_native_window_title(handle: isize, title: &str) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::SetWindowTextW;
    use windows::core::PCWSTR;

    if handle == 0 {
        return;
    }
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `handle` is the live Win32 HWND returned by `AppScope::platform_handle` on the UI thread,
    // and `wide` is NUL-terminated for the duration of the synchronous `SetWindowTextW` call.
    unsafe {
        let _ = SetWindowTextW(HWND(handle as *mut _), PCWSTR(wide.as_ptr()));
    }
}

/// Initiates a native Windows titlebar drag so dragging the empty tab strip moves and snaps the window.
///
/// Must be called on the UI thread outside any `state` mutex lock, `WINDOW_CHROME` borrow,
/// `PixelSurface` callback, or `UiSender` channel drain, because `WM_NCLBUTTONDOWN(HTCAPTION)` enters
/// a synchronous Win32 modal move loop that pumps Avalonia dispatcher callbacks and resize events.
#[cfg(windows)]
fn begin_window_drag(handle: isize) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetActiveWindow, GetAsyncKeyState, ReleaseCapture, VK_LBUTTON, VK_RBUTTON,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, HTCAPTION, SM_SWAPBUTTON, SendMessageW, WM_NCLBUTTONDOWN,
    };

    // SAFETY: Called on the UI thread via `AppContext::post` in response to a primary mouse press on our
    // window; `ReleaseCapture` + `WM_NCLBUTTONDOWN(HTCAPTION)` is the documented Win32 idiom for custom
    // titlebar dragging. Checking `GetAsyncKeyState` avoids entering a modal move loop if the button was
    // already released before this posted callback ran.
    unsafe {
        let primary_vk = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
            VK_RBUTTON
        } else {
            VK_LBUTTON
        };
        if (GetAsyncKeyState(i32::from(primary_vk.0)).cast_unsigned() & 0x8000) == 0 {
            return;
        }
        let hwnd = if handle != 0 {
            HWND(handle as *mut _)
        } else {
            GetActiveWindow()
        };
        if !hwnd.0.is_null() {
            let _ = ReleaseCapture();
            let _ = SendMessageW(
                hwnd,
                WM_NCLBUTTONDOWN,
                Some(WPARAM(HTCAPTION as usize)),
                Some(LPARAM(0)),
            );
        }
    }
}

/// Filters bookmarks by both text query and optional folder name.
fn filter_bookmarks(bookmarks: &BookmarksStore, query: &str, folder: &str) -> Vec<crate::storage::Bookmark> {
    bookmarks
        .search(query)
        .into_iter()
        .filter(|bm| folder.is_empty() || bm.folder.eq_ignore_ascii_case(folder))
        .cloned()
        .collect()
}

/// Returns the caption-button inset to reserve on the tab strip (Windows integrated titlebar only).
fn caption_inset_for_fullscreen(fullscreen: bool) -> f64 {
    #[cfg(windows)]
    {
        if fullscreen { 0.0 } else { CAPTION_INSET_DIPS }
    }
    #[cfg(not(windows))]
    {
        let _ = fullscreen;
        0.0
    }
}

fn with_chrome<R>(action: impl FnOnce(&mut WindowChrome) -> R) -> Option<R> {
    WINDOW_CHROME.with_borrow_mut(|chrome| chrome.as_mut().map(action))
}

#[derive(Default)]
struct State {
    surface: Option<PixelSurface>,
    metrics: SurfaceMetrics,
    desktop: (u32, u32),
    /// Scale factor last requested for the remote desktop (percent, e.g. 100).
    desktop_scale: u32,
    /// Most recent desktop size and scale requested at connect or via `RdpInputEvent::Resize`.
    last_desktop_request: Option<(u16, u16, u32)>,
    /// Monotonic counter invalidating stale `ChromeTimeout` timers across reconnects/reactivations.
    chrome_wait_gen: u64,
    input: Option<RdpInputSender>,
    keyboard: Database,
    started: bool,
    /// Native window handle reused on reconnect for WebAuthn dialogs.
    window_handle: isize,
    /// Session options retained so the Reconnect button can start a fresh session.
    options: Option<Options>,
    /// Reusable host-connection factory for initial connect and Reconnect.
    connect: Option<Connect>,
    pointer: Option<(u32, u32, u32, u32)>,
    mouse: (f64, f64),
    /// The rows at the top of the window the pixel-surface chrome takes, in device pixels; 0 while the server draws it.
    chrome_height: u32,
    /// Additional rows taken by the native bookmarks bar directly below the toolbar, in device pixels.
    bookmarks_bar_height: u32,
    /// The pointer is over the chrome, which shows its own cursor.
    over_chrome: bool,
    /// A button went down on the desktop, which takes the pointer until it comes up.
    desktop_capture: bool,
    /// Keys whose press the chrome took, so their release stays from the page too.
    chrome_keys: Vec<rustolonia::PhysicalKey>,
    link: now::Link,
    resizes: Option<mpsc::Sender<(u16, u16, u32)>>,
    /// The chrome needs frames for its animations.
    animating: Arc<AtomicBool>,
    /// The window's own messages, for timers.
    messages: Option<rustolonia::UiSender<Message>>,
}

impl State {
    fn send(&self, events: SmallVec<[FastPathInputEvent; 2]>) {
        if events.is_empty() {
            return;
        }
        if let Some(input) = &self.input
            && let Err(error) = input.try_send(RdpInputEvent::FastPath(events))
        {
            tracing::debug!(%error, "Dropped input the session could not take");
        }
    }

    /// Total rows above the remote desktop (pixel-surface chrome + optional bookmarks bar), in device pixels.
    fn top_inset(&self) -> u32 {
        self.chrome_height + self.bookmarks_bar_height
    }

    /// The bottom of the pixel-surface toolbar, in device-independent pixels.
    fn chrome_top_dips(&self) -> f64 {
        f64::from(self.chrome_height) / self.metrics.scaling.max(0.1)
    }

    /// The window's area the desktop shows in, in device pixels, below the chrome and bookmarks bar.
    fn desktop_area(&self) -> (u32, u32) {
        let (width, height) = self.metrics.physical_size();
        (width, height.saturating_sub(self.top_inset()))
    }

    /// Where a surface position in device-independent pixels falls on the remote desktop.
    fn desktop_position(&self, x: f64, y: f64) -> MousePosition {
        let (width, height) = self.desktop_area();
        let top = f64::from(self.top_inset());
        let scale = |value: f64, offset: f64, physical: u32, desktop: u32| -> u16 {
            if physical == 0 || desktop == 0 {
                return 0;
            }
            let position = (value * self.metrics.scaling - offset) * f64::from(desktop) / f64::from(physical);
            // Clamped to the desktop, so the cast cannot truncate.
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "clamped to the desktop"
            )]
            let position = position.clamp(0.0, f64::from(desktop - 1)) as u16;
            position
        };
        MousePosition {
            x: scale(x, 0.0, width, self.desktop.0),
            y: scale(y, top, height, self.desktop.1),
        }
    }

    /// The desktop size for the window's area below the chrome, and the scale factor to report with it.
    fn desktop_request(&self) -> (u16, u16, u32) {
        let (width, height) = desktop_size(self.desktop_area());
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "scaling is 1 to 4"
        )]
        let scale_factor = (self.metrics.scaling * 100.0).round() as u32;
        (width, height, scale_factor)
    }

    /// Builds fresh redirected devices on the UI thread for initial connection or reconnect.
    fn build_devices(&self) -> session::Devices {
        let options = self.options.unwrap_or(Options {
            share_location: false,
            drive_access: DriveAccess::AllDrives,
            client_chrome: true,
            client_prompts: true,
        });
        let chrome = (options.client_chrome || options.client_prompts)
            .then(|| {
                let messages = self.messages.clone()?;
                let deliver: now::Deliver = Arc::new(move |update| {
                    let _ = messages.send(Message::Browser(update));
                });
                Some((self.link.clone(), deliver))
            })
            .flatten();
        session::Devices {
            // The clipboard host lives on `WindowChrome` for the window's lifetime and is attached per session.
            #[cfg(windows)]
            clipboard: None,
            #[cfg(windows)]
            keyboard_layout: crate::devices::keyboard_layout(),
            #[cfg(not(windows))]
            keyboard_layout: None,
            location: options.share_location,
            drive_access: options.drive_access,
            chrome,
            window: self.window_handle,
        }
    }

    /// Schedules a fallback to server-drawn chrome if the `NOW-BROWSER` channel does not rejoin in time.
    fn schedule_chrome_timeout(&mut self) {
        self.chrome_wait_gen = self.chrome_wait_gen.wrapping_add(1);
        let generation = self.chrome_wait_gen;
        let Some(messages) = self.messages.clone() else {
            return;
        };
        std::thread::spawn(move || {
            std::thread::sleep(CHROME_WAIT);
            let _ = messages.send(Message::ChromeTimeout(generation));
        });
    }

    /// Starts (or reconnects) the browser session on a background thread using the current desktop size.
    fn spawn_session(&mut self, devices: session::Devices) {
        let (Some(connect), Some(messages)) = (self.connect.clone(), self.messages.clone()) else {
            return;
        };
        let (width, height, scale_factor) = self.desktop_request();
        self.desktop = (0, 0);
        self.desktop_scale = scale_factor;
        self.last_desktop_request = Some((width, height, scale_factor));
        self.chrome_wait_gen = self.chrome_wait_gen.wrapping_add(1);
        let chrome_wait_gen = self.chrome_wait_gen;
        let waits = devices.chrome.is_some();
        std::thread::spawn(move || {
            let started = connect((width, height)).and_then(|host| {
                let joined_existing = host.joined_existing;
                let session_messages = messages.clone();
                let input = session::start(&host, width, height, scale_factor, devices, move |event| {
                    let connected = matches!(event, Event::Connected);
                    let _ = session_messages.send(Message::Session(event));
                    if connected && waits {
                        let messages = session_messages.clone();
                        std::thread::spawn(move || {
                            std::thread::sleep(CHROME_WAIT);
                            let _ = messages.send(Message::ChromeTimeout(chrome_wait_gen));
                        });
                    }
                })?;
                Ok((input, joined_existing))
            });
            let _ = messages.send(match started {
                Ok((input, joined_existing)) => Message::Ready { input, joined_existing },
                Err(error) => Message::Failed(format!("{error:#}")),
            });
        });
    }

    /// Whether the bookmarks bar should take space below the toolbar: hidden when disabled, fullscreen, or empty.
    fn bookmarks_bar_visible(window: &WindowChrome) -> bool {
        window.chrome.shown() && window.settings.show_bookmarks_bar && !window.bookmarks.items().is_empty()
    }

    /// Places the desktop below the chrome and bookmarks bar and, while the window shows it, the chrome above.
    fn place(&mut self, surface: &PixelSurface, window: &mut WindowChrome) -> rustolonia::Result<()> {
        let scaling = self.metrics.scaling.max(0.1);
        let (width, _) = self.metrics.physical_size();
        window.chrome.resize(width, scaling);
        self.chrome_height = window.chrome.height();
        let show_bar = Self::bookmarks_bar_visible(window);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "BOOKMARKS_BAR_HEIGHT * scaling is small and non-negative"
        )]
        let bar_px = if show_bar {
            (BOOKMARKS_BAR_HEIGHT * scaling).round() as u32
        } else {
            0
        };
        self.bookmarks_bar_height = bar_px;
        let top = f64::from(self.chrome_height) / scaling;
        if window.chrome.shown() {
            let (width, height) = window.chrome.size();
            surface.set_layer_pixels(CHROME, width, height, PixelFormat::Bgra8, window.chrome.snapshot())?;
            surface.place_layer(
                CHROME,
                Placement::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: f64::from(width) / scaling,
                    height: top,
                },
                Interpolation::None,
                1.0,
            )?;
        } else {
            surface.set_layer(CHROME, 0, 0, PixelFormat::Bgra8)?;
        }
        window
            .overlays
            .bookmarks_bar
            .refresh(show_bar, top, window.bookmarks.items())?;
        self.sync_new_tab(window)?;
        self.place_desktop(surface)?;
        self.place_pointer(surface)
    }

    /// Applies the resolved light or dark theme across the chrome surface and all native overlays.
    fn apply_theme(&self, surface: &PixelSurface, window: &mut WindowChrome) -> rustolonia::Result<()> {
        if let Some(frame) = window.window.as_ref() {
            let requested = match window.settings.theme {
                ThemeMode::System => "Default",
                ThemeMode::Light => "Light",
                ThemeMode::Dark => "Dark",
            };
            if frame.requested_theme_variant().ok().flatten().as_deref() != Some(requested) {
                frame.set_requested_theme_variant(requested)?;
            }
        }
        let theme = resolve_theme(window.settings.theme, window.window.as_ref());
        window.chrome.set_theme(theme);
        window.overlays.set_theme(theme)?;
        window.bubble.set_theme(theme)?;
        window.find.set_theme(theme)?;
        window.downloads_panel.set_theme(theme)?;
        window.page_context_menu.set_theme(theme)?;
        window.external_handoff.set_theme(theme)?;
        window.cred_save_card.set_theme(theme)?;
        window.notification_toast.set_theme(theme)?;
        window.crashed_tab.set_theme(theme)?;
        if let Some(card) = &window.card {
            card.set_theme(theme)?;
        }
        let dark = theme == Theme::Dark;
        let (reduced_motion, contrast) = now::detect_host_accessibility();
        let appearance = (dark, reduced_motion, contrast);
        if window.granted.env_appearance
            && window.last_sent_appearance != Some(appearance)
            && let Some(input) = &self.input
        {
            self.link.env_appearance(input, dark, reduced_motion, contrast);
            window.last_sent_appearance = Some(appearance);
        }
        let bg = match theme {
            Theme::Dark => 0xFF20_2124,
            Theme::Light => 0xFFF8_F9FA,
        };
        surface.set_background(Some(bg))?;
        self.draw(surface, window)
    }

    /// Shows the built-in New Tab Page when the active tab is blank and no modal overlay is open.
    fn sync_new_tab(&self, window: &mut WindowChrome) -> rustolonia::Result<()> {
        let visible = window.chrome.shown()
            && window.chrome.active_is_blank()
            && window.overlays.active_panel().is_none()
            && window.fullscreen.is_none()
            && window.browser_fullscreen.is_none();
        window
            .overlays
            .new_tab
            .refresh(visible, self.page_top(), window.settings.search_engine.label())
    }

    /// Places the desktop in the window's area below the chrome and bookmarks bar.
    fn place_desktop(&self, surface: &PixelSurface) -> rustolonia::Result<()> {
        let top = self.page_top();
        surface.place_layer(
            DESKTOP,
            Placement::Rect {
                x: 0.0,
                y: top,
                width: self.metrics.width,
                height: (self.metrics.height - top).max(0.0),
            },
            Interpolation::None,
            1.0,
        )
    }

    /// Asks for the desktop the window's area now has room for.
    fn request_desktop(&self) {
        if let Some(resizes) = &self.resizes {
            let _ = resizes.send(self.desktop_request());
        }
    }

    /// Changes who draws the chrome, moving the desktop to match.
    fn set_mode(&mut self, surface: &PixelSurface, chrome: &mut WindowChrome, mode: Mode) -> rustolonia::Result<()> {
        if chrome.chrome.mode() == mode {
            return Ok(());
        }
        tracing::info!(?mode, "Chrome");
        if chrome.chrome.set_mode(mode) {
            if !chrome.chrome.shown() {
                self.over_chrome = false;
                self.chrome_keys.clear();
                chrome.overlays.omnibox.hide()?;
            }
            self.place(surface, chrome)?;
            self.request_desktop();
        }
        self.refresh_prompt(chrome)?;
        self.retitle(chrome)
    }

    /// Keeps toolbar shell badges (Home button, bookmark star, downloads indicator, profile pill) synchronized.
    fn sync_shell(&self, window: &mut WindowChrome) {
        let bookmarked = window
            .chrome
            .active_url()
            .is_some_and(|url| window.bookmarks.is_bookmarked(url));
        let has_downloads = !window.downloads.is_empty() || !window.downloads_store.items().is_empty();
        window.chrome.set_shell(ShellState {
            show_home: window.settings.show_home_button,
            bookmarked,
            show_downloads: has_downloads,
            downloads_active: window.downloads.has_active(),
            show_profile: true,
            new_tab_url: window.settings.effective_new_tab_url().map(str::to_owned),
        });
    }

    /// Refreshes the omnibox autocomplete dropdown while the address field has keyboard focus.
    fn refresh_omnibox(&self, window: &mut WindowChrome) -> rustolonia::Result<()> {
        if !window.chrome.shown() || !window.chrome.takes_keys() {
            window.omnibox_request = None;
            return window.overlays.omnibox.hide();
        }
        let query = window.chrome.address_text().to_owned();
        if query.trim().is_empty()
            && window.bookmarks.items().is_empty()
            && window.history_store.items().is_empty()
            && !window.granted.omnibox
        {
            window.omnibox_request = None;
            return window.overlays.omnibox.hide();
        }
        let suggestions = omnibox::suggest(&query, &window.bookmarks, &window.history_store, &window.settings, 8);
        window.overlays.omnibox.show(&suggestions, self.chrome_top_dips())?;
        if window.granted.omnibox
            && let Some(input) = &self.input
        {
            let tab_id = window.chrome.active_tab().unwrap_or(0);
            let cursor = u32::try_from(query.encode_utf16().count()).unwrap_or(0);
            window.last_request = window.last_request.wrapping_add(1).max(1);
            let req_id = window.last_request;
            window.omnibox_request = Some((req_id, query.clone()));
            self.link.omnibox_query(input, req_id, tab_id, cursor, &query);
        }
        Ok(())
    }

    /// Records visited HTTP(S) URLs into profile history and saves open tabs for session restore.
    fn record_history_and_session(&self, window: &mut WindowChrome) {
        if window.profile.guest {
            return;
        }
        let Some(dir) = window.profile.profile_dir.as_deref() else {
            return;
        };
        let ordered = window.chrome.ordered_tabs();
        let mut history_dirty = false;
        for tab in &ordered {
            if !(tab.url.starts_with("http://") || tab.url.starts_with("https://")) {
                continue;
            }
            let changed = match window.last_recorded.get(&tab.id) {
                Some((prev_url, prev_title)) if prev_url == &tab.url => {
                    !tab.title.is_empty() && tab.title != tab.url && prev_title != &tab.title
                }
                _ => true,
            };
            if changed {
                if window.history_store.record(&tab.url, &tab.title) {
                    history_dirty = true;
                }
                window
                    .last_recorded
                    .insert(tab.id, (tab.url.clone(), tab.title.clone()));
            }
        }
        if history_dirty && let Err(error) = window.history_store.save(&HistoryStore::path(dir)) {
            tracing::warn!(%error, "Failed to save browsing history");
        }
        // Do not overwrite `session.json` until initial startup/restored tabs settle or the user interacts.
        if window.startup_plan.is_active() {
            return;
        }
        let tabs: Vec<SavedTab> = ordered
            .iter()
            .filter(|tab| !is_blank_url(&tab.url))
            .map(|tab| SavedTab {
                url: tab.url.clone(),
                title: tab.title.clone(),
                pinned: tab.pinned,
                muted: tab.muted,
            })
            .collect();
        let active_index = ordered
            .iter()
            .filter(|tab| !is_blank_url(&tab.url))
            .position(|tab| tab.active)
            .unwrap_or(0);
        let closed_tabs = window.chrome.closed_tabs().to_vec();
        if window.session_store.tabs != tabs
            || window.session_store.active_index != active_index
            || window.session_store.closed_tabs != closed_tabs
        {
            window.session_store.tabs = tabs;
            window.session_store.active_index = active_index;
            window.session_store.closed_tabs = closed_tabs;
            if let Err(error) = window.session_store.save(&SessionStore::path(dir)) {
                tracing::warn!(%error, "Failed to save session");
            }
        }
    }

    /// Applies pending startup/session-restore navigation once connected and client chrome is active.
    fn maybe_apply_startup(&self, window: &mut WindowChrome) {
        if window.joined_existing || !window.granted.chrome || !window.startup_plan.is_active() {
            return;
        }
        let ordered = window.chrome.ordered_tabs();
        let actions = advance_startup(&mut window.startup_plan, &ordered, Instant::now());
        if actions.is_empty() {
            return;
        }
        let commands: Vec<NowBrowserTabCommandMsg> = actions
            .into_iter()
            .filter_map(|action| match action {
                StartupAction::Navigate { tab_id, url } => {
                    Some(NowBrowserTabCommandMsg::new(tab_id, Command::NAVIGATE).with_text(url))
                }
                StartupAction::NewTab(url) => window.chrome.new_tab_command(Some(url)),
                StartupAction::SetPinned { tab_id, pinned } => {
                    Some(NowBrowserTabCommandMsg::new(tab_id, Command::SET_PINNED).with_value(u32::from(pinned)))
                }
                StartupAction::SetMuted { tab_id, muted } => {
                    Some(NowBrowserTabCommandMsg::new(tab_id, Command::SET_MUTED).with_value(u32::from(muted)))
                }
                StartupAction::Activate { tab_id } => Some(NowBrowserTabCommandMsg::new(tab_id, Command::ACTIVATE)),
            })
            .collect();
        self.send_commands(commands);
    }

    /// Restores saved per-origin zoom when entering an origin and persists user zoom changes.
    fn sync_tab_zoom(&self, window: &mut WindowChrome, tab_id: u32, zoom_changed: bool) {
        let Some(url) = window.chrome.tab_url(tab_id).map(str::to_owned) else {
            return;
        };
        let reported = u16::try_from(window.chrome.tab_zoom(tab_id)).unwrap_or(100);
        match reconcile_tab_zoom(
            &mut window.tab_zoom,
            &mut window.site_prefs,
            tab_id,
            &url,
            reported,
            zoom_changed,
            Instant::now(),
        ) {
            ZoomAction::None => {}
            ZoomAction::Apply(saved) => {
                self.send_commands(vec![
                    NowBrowserTabCommandMsg::new(tab_id, Command::SET_ZOOM).with_value(u32::from(saved)),
                ]);
            }
            ZoomAction::Persist => {
                if let Some(dir) = window.profile.profile_dir.as_deref()
                    && let Err(error) = window.site_prefs.save(&SitePrefsStore::path(dir))
                {
                    tracing::warn!(%error, "Failed to save site preferences");
                }
            }
        }
    }

    fn profile_rows(&self, window: &WindowChrome) -> Vec<ProfileRowInfo> {
        let mut names = window.profile.layout.profiles();
        if !window.profile.guest && !names.iter().any(|n| n == &window.profile.profile_name) {
            names.push(window.profile.profile_name.clone());
            names.sort_unstable();
        }
        if !names.iter().any(|n| n == "Default") {
            names.insert(0, "Default".to_owned());
        }
        names
            .into_iter()
            .map(|name| {
                let current = !window.profile.guest && name == window.profile.profile_name;
                let running =
                    (current && !window.profile.is_remote()) || window.profile.layout.is_profile_running(&name);
                ProfileRowInfo { name, current, running }
            })
            .collect()
    }

    /// Toggles user-initiated F11 browser fullscreen, hiding or restoring the chrome.
    fn toggle_browser_fullscreen(
        &mut self,
        surface: &PixelSurface,
        window: &mut WindowChrome,
    ) -> rustolonia::Result<()> {
        if let Some((tab, _)) = window.fullscreen {
            self.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::EXIT_FULLSCREEN)]);
            return self.leave_fullscreen(surface, window);
        }
        let Some(frame) = window.window.clone() else {
            return Ok(());
        };
        let exit_restore = window
            .browser_fullscreen
            .take()
            .or_else(|| matches!(frame.window_state(), Ok(WindowState::FullScreen)).then_some(WindowState::Normal));
        if let Some(restore) = exit_restore {
            window.hint.show_message(None)?;
            window.chrome.set_caption_inset(caption_inset_for_fullscreen(false));
            self.set_window_state(restore);
            if window.chrome.set_fullscreen(false) {
                self.place(surface, window)?;
                self.request_desktop();
            }
            surface.focus()?;
        } else {
            let restore = match frame.window_state().unwrap_or(WindowState::Normal) {
                WindowState::FullScreen => WindowState::Normal,
                other => other,
            };
            window.browser_fullscreen = Some(restore);
            window.chrome.set_caption_inset(caption_inset_for_fullscreen(true));
            self.set_window_state(WindowState::FullScreen);
            if window.chrome.set_fullscreen(true) {
                self.over_chrome = false;
                self.chrome_keys.clear();
                window.overlays.omnibox.hide()?;
                window.overlays.tooltip.hide()?;
                self.place(surface, window)?;
                self.request_desktop();
            }
            surface.focus()?;
            window.hints += 1;
            window.hint.show_message(Some(BROWSER_FULLSCREEN_HINT))?;
            if let Some(messages) = self.messages.clone() {
                let hint = window.hints;
                std::thread::spawn(move || {
                    std::thread::sleep(FULLSCREEN_HINT);
                    let _ = messages.send(Message::HideHint(hint));
                });
            }
        }
        Ok(())
    }

    /// Dispatches high-level actions emitted by the toolbar or keyboard shortcuts.
    fn handle_chrome_actions(
        &mut self,
        surface: &PixelSurface,
        window: &mut WindowChrome,
        actions: Vec<ChromeAction>,
    ) -> rustolonia::Result<()> {
        for action in actions {
            match action {
                ChromeAction::SubmitAddress { text, new_tab } => {
                    let picked = window.overlays.omnibox.selected_url();
                    window.overlays.omnibox.hide()?;
                    window.omnibox_typed = None;
                    let resolved = picked.or_else(|| omnibox::resolve_input(&text, &window.settings));
                    if let Some(resolved) = resolved {
                        let cmd = if new_tab {
                            window.chrome.new_tab_command(Some(resolved))
                        } else {
                            window.chrome.open_url_command(resolved)
                        };
                        let commands: Vec<_> = cmd.into_iter().collect();
                        note_user_tab_activity(&mut window.startup_plan, &commands);
                        self.send_commands(commands);
                    }
                }
                ChromeAction::GoHome => {
                    let home = window.settings.effective_homepage().to_owned();
                    if let Some(url) = omnibox::resolve_input(&home, &window.settings) {
                        let commands: Vec<_> = window.chrome.open_url_command(url).into_iter().collect();
                        note_user_tab_activity(&mut window.startup_plan, &commands);
                        self.send_commands(commands);
                    }
                }
                ChromeAction::ToggleBookmark => {
                    self.open_bookmark_popover(surface, window)?;
                }
                ChromeAction::ToggleDownloads => {
                    window
                        .downloads_panel
                        .toggle(&window.downloads, window.downloads_store.items())?;
                }
                ChromeAction::OpenProfiles => {
                    if window.overlays.active_panel() == Some(PanelKind::Profiles) {
                        window.overlays.close_panel()?;
                    } else {
                        window.overlays.omnibox.hide()?;
                        window.chrome.blur();
                        let rows = self.profile_rows(window);
                        window.overlays.set_active_panel(PanelKind::Profiles)?;
                        let note = if window.profile.guest {
                            if let Some(addr) = window.profile.remote_addr.as_deref() {
                                format!("Guest session on {addr}: no browsing data is saved locally.")
                            } else {
                                "Guest session: cookies, history and session are discarded on exit.".to_owned()
                            }
                        } else if let Some(addr) = window.profile.remote_addr.as_deref() {
                            format!(
                                "Remote server ({addr}): bookmarks, history, settings, tabs and site prefs are saved locally in \"{}\".",
                                window.profile.profile_name
                            )
                        } else {
                            "Each profile keeps its own cookies, bookmarks, history and settings.".to_owned()
                        };
                        window.overlays.profiles.open(&rows, self.page_top(), &note)?;
                    }
                    self.sync_new_tab(window)?;
                }
                ChromeAction::OpenMenu => {
                    window.overlays.omnibox.hide()?;
                    let zoom = window.chrome.active_zoom();
                    window
                        .overlays
                        .menu
                        .open(surface.control(), window.settings.show_bookmarks_bar, zoom)?;
                }
                ChromeAction::OpenSettings => {
                    if window.overlays.active_panel() == Some(PanelKind::Settings) {
                        window.overlays.close_panel()?;
                    } else {
                        window.overlays.omnibox.hide()?;
                        window.chrome.blur();
                        window.overlays.set_active_panel(PanelKind::Settings)?;
                        let scope = if window.profile.is_remote() {
                            SettingsScope::RemoteServer
                        } else {
                            SettingsScope::LocalServer
                        };
                        let note = if window.profile.guest {
                            "Guest session settings are temporary and not written to disk."
                        } else if window.profile.is_remote() {
                            "Saved locally in this profile. Server-side proxy, device, and timeout options are managed by the remote container."
                        } else {
                            ""
                        };
                        window
                            .overlays
                            .settings
                            .open(&window.settings, scope, self.page_top(), note)?;
                        window.overlays.settings.refresh_site_prefs(&window.site_prefs)?;
                    }
                    self.sync_new_tab(window)?;
                }
                ChromeAction::OpenHistory => {
                    if window.overlays.active_panel() == Some(PanelKind::History) {
                        window.overlays.close_panel()?;
                    } else {
                        window.overlays.omnibox.hide()?;
                        window.chrome.blur();
                        window.overlays.set_active_panel(PanelKind::History)?;
                        window
                            .overlays
                            .history
                            .open_history(window.history_store.items(), self.page_top())?;
                    }
                    self.sync_new_tab(window)?;
                }
                ChromeAction::OpenBookmarksManager => {
                    if window.overlays.active_panel() == Some(PanelKind::Bookmarks) {
                        window.overlays.close_panel()?;
                    } else {
                        window.overlays.omnibox.hide()?;
                        window.chrome.blur();
                        window.overlays.set_active_panel(PanelKind::Bookmarks)?;
                        let folders = window.bookmarks.folders();
                        window.overlays.bookmarks.open_bookmarks(
                            window.bookmarks.items(),
                            &folders,
                            self.page_top(),
                        )?;
                    }
                    self.sync_new_tab(window)?;
                }
                ChromeAction::ToggleBookmarksBar => {
                    window.settings.show_bookmarks_bar = !window.settings.show_bookmarks_bar;
                    if let Some(dir) = window.profile.profile_dir.as_deref()
                        && let Err(error) = window.settings.save(&Settings::path(dir))
                    {
                        tracing::warn!(%error, "Failed to save settings");
                    }
                    self.place(surface, window)?;
                    self.request_desktop();
                    self.refresh_prompt(window)?;
                    self.refresh_overlays(window)?;
                }
                ChromeAction::OpenClearData => {
                    if window.overlays.active_panel() == Some(PanelKind::ClearData) {
                        window.overlays.close_panel()?;
                    } else {
                        window.overlays.omnibox.hide()?;
                        window.chrome.blur();
                        window.overlays.set_active_panel(PanelKind::ClearData)?;
                        let scope = if window.profile.is_remote() {
                            ClearScope::ClientOnly
                        } else {
                            ClearScope::LocalProfile
                        };
                        let note = if window.profile.guest {
                            "Guest data is cleared automatically when this window closes."
                        } else {
                            ""
                        };
                        window.overlays.clear_data.open(self.page_top(), scope, note)?;
                    }
                    self.sync_new_tab(window)?;
                }
                ChromeAction::ToggleFullscreen => {
                    self.toggle_browser_fullscreen(surface, window)?;
                }
                ChromeAction::NewWindow => {
                    if window.profile.is_remote() {
                        tracing::info!("New local window is disabled during --connect remote sessions");
                        continue;
                    }
                    let target = (!window.profile.guest).then_some(window.profile.profile_name.as_str());
                    if let Err(error) =
                        window
                            .profile
                            .layout
                            .spawn_window(target, window.profile.guest, &window.profile.server_target)
                    {
                        tracing::warn!(%error, "Failed to open new window");
                    }
                }
                ChromeAction::NewGuestWindow => {
                    if window.profile.is_remote() {
                        tracing::info!("New local guest window is disabled during --connect remote sessions");
                        continue;
                    }
                    if let Err(error) = window
                        .profile
                        .layout
                        .spawn_window(None, true, &window.profile.server_target)
                    {
                        tracing::warn!(%error, "Failed to open guest window");
                    }
                }
                ChromeAction::CloseWindow => {
                    if let Some(messages) = &self.messages {
                        let _ = messages.send(Message::CloseWindow);
                    }
                }
                ChromeAction::OmniboxMove(delta) => {
                    if window.omnibox_typed.is_none() {
                        window.omnibox_typed = Some(window.chrome.address_text().to_owned());
                    }
                    if let Some(preview) = window.overlays.omnibox.move_selection(delta)? {
                        window.chrome.preview_address(&preview);
                    } else if let Some(original) = window.omnibox_typed.take() {
                        window.chrome.preview_address(&original);
                    }
                }
                ChromeAction::OmniboxChanged => {
                    window.omnibox_typed = None;
                    self.refresh_omnibox(window)?;
                }
            }
        }
        Ok(())
    }

    /// Saves the current page as a bookmark if not already saved, then opens the inline bookmark popover.
    fn open_bookmark_popover(&mut self, surface: &PixelSurface, window: &mut WindowChrome) -> rustolonia::Result<()> {
        if window.overlays.active_panel() == Some(PanelKind::BookmarkPopover) {
            window.overlays.close_panel()?;
            self.sync_new_tab(window)?;
            return Ok(());
        }
        let Some(url) = window.chrome.active_url().map(str::to_owned) else {
            return Ok(());
        };
        if url.is_empty() || url == devolutions_browser_chrome::BLANK_PAGE {
            return Ok(());
        }
        let was_shown = window.overlays.bookmarks_bar.is_shown();
        let (bookmark, newly_added) = match window.bookmarks.get(&url).cloned() {
            Some(bm) => (bm, false),
            None => {
                let title = window.chrome.title().unwrap_or(&url).to_owned();
                window.bookmarks.upsert(&url, &title, "");
                if let Some(dir) = window.profile.profile_dir.as_deref()
                    && let Err(error) = window.bookmarks.save(&BookmarksStore::path(dir))
                {
                    tracing::warn!(%error, "Failed to save bookmarks");
                }
                let saved = window.bookmarks.get(&url).cloned().unwrap_or(crate::storage::Bookmark {
                    url: url.clone(),
                    title,
                    folder: String::new(),
                    added_at: 0,
                });
                (saved, true)
            }
        };
        self.sync_shell(window);
        let now_shown = Self::bookmarks_bar_visible(window);
        if now_shown != was_shown {
            self.place(surface, window)?;
            self.request_desktop();
            self.refresh_prompt(window)?;
            self.refresh_overlays(window)?;
        } else {
            window
                .overlays
                .bookmarks_bar
                .refresh(now_shown, self.chrome_top_dips(), window.bookmarks.items())?;
        }
        window.overlays.omnibox.hide()?;
        window.chrome.blur();
        window.overlays.set_active_panel(PanelKind::BookmarkPopover)?;
        window
            .overlays
            .bookmark_popover
            .open(&bookmark, newly_added, self.chrome_top_dips())?;
        self.sync_new_tab(window)
    }

    /// Dispatches events coming from native overlays (bookmarks bar, omnibox, menu, modal panels).
    fn handle_overlay_event(
        &mut self,
        surface: &PixelSurface,
        window: &mut WindowChrome,
        event: OverlayEvent,
    ) -> rustolonia::Result<()> {
        match event {
            OverlayEvent::OpenUrl { url, new_tab } => {
                window.overlays.omnibox.hide()?;
                window.omnibox_typed = None;
                window.overlays.close_panel()?;
                window.chrome.blur();
                let cmd = if new_tab {
                    window.chrome.new_tab_command(Some(url))
                } else {
                    window.chrome.open_url_command(url)
                };
                let commands: Vec<_> = cmd.into_iter().collect();
                note_user_tab_activity(&mut window.startup_plan, &commands);
                self.send_commands(commands);
                self.sync_new_tab(window)?;
                surface.focus()?;
            }
            OverlayEvent::SubmitSearch(query) => {
                if let Some(resolved) = omnibox::resolve_input(&query, &window.settings) {
                    window.overlays.omnibox.hide()?;
                    window.omnibox_typed = None;
                    window.overlays.close_panel()?;
                    window.chrome.blur();
                    let commands: Vec<_> = window.chrome.open_url_command(resolved).into_iter().collect();
                    note_user_tab_activity(&mut window.startup_plan, &commands);
                    self.send_commands(commands);
                    self.sync_new_tab(window)?;
                    surface.focus()?;
                }
            }
            OverlayEvent::ClosePanel => {
                window.overlays.close_panel()?;
                self.sync_new_tab(window)?;
                surface.focus()?;
            }
            OverlayEvent::SaveSettings(next) => {
                let was_shown = window.overlays.bookmarks_bar.is_shown();
                let theme_changed = window.settings.theme != next.theme;
                window.settings = next;
                let note = if let Some(dir) = window.profile.profile_dir.as_deref() {
                    match window.settings.save(&Settings::path(dir)) {
                        Ok(()) if window.profile.is_remote() => {
                            "Saved locally. Proxy, device and idle timeout only apply to local servers."
                        }
                        Ok(()) => "Saved automatically. Proxy, device and idle timeout apply on next profile start.",
                        Err(error) => {
                            tracing::warn!(%error, "Failed to save settings");
                            "Could not save settings to disk."
                        }
                    }
                } else {
                    "Applied for this session (not written to disk)."
                };
                self.sync_shell(window);
                if theme_changed {
                    self.apply_theme(surface, window)?;
                }
                if Self::bookmarks_bar_visible(window) != was_shown {
                    self.place(surface, window)?;
                    self.request_desktop();
                    self.refresh_prompt(window)?;
                    self.refresh_overlays(window)?;
                }
                window.overlays.settings.set_status(note)?;
            }
            OverlayEvent::RevokeSitePermission { origin, permission } => {
                if window.site_prefs.remove_permission(&origin, &permission) {
                    if window.granted.site_permissions
                        && let Some(input) = &self.input
                        && let Some(code) = crate::storage::permission_from_key(&permission)
                    {
                        self.link.site_permission_set(
                            input,
                            &origin,
                            code,
                            now_browser_pdu::NowBrowserSitePermissionSetting::ASK,
                        );
                    }
                    let note = if !window.profile.guest
                        && let Some(dir) = window.profile.profile_dir.as_deref()
                    {
                        match window.site_prefs.save(&SitePrefsStore::path(dir)) {
                            Ok(()) => "Removed saved site permission.",
                            Err(error) => {
                                tracing::warn!(%error, "Failed to save site preferences");
                                "Could not save site preferences to disk."
                            }
                        }
                    } else {
                        "Removed site permission for this session."
                    };
                    window.overlays.settings.refresh_site_prefs(&window.site_prefs)?;
                    window.overlays.settings.set_status(note)?;
                }
            }
            OverlayEvent::ResetSiteZoom(origin) => {
                if window.site_prefs.remove_zoom(&origin) {
                    window.tab_zoom.clear();
                    let note = if !window.profile.guest
                        && let Some(dir) = window.profile.profile_dir.as_deref()
                    {
                        match window.site_prefs.save(&SitePrefsStore::path(dir)) {
                            Ok(()) => "Reset saved zoom level.",
                            Err(error) => {
                                tracing::warn!(%error, "Failed to save site preferences");
                                "Could not save site preferences to disk."
                            }
                        }
                    } else {
                        "Reset zoom level for this session."
                    };
                    window.overlays.settings.refresh_site_prefs(&window.site_prefs)?;
                    window.overlays.settings.set_status(note)?;
                }
            }
            OverlayEvent::ClearAllSitePrefs => {
                if window.granted.site_permissions
                    && let Some(input) = &self.input
                {
                    for (origin, key, _) in window.site_prefs.permission_entries() {
                        if let Some(code) = crate::storage::permission_from_key(&key) {
                            self.link.site_permission_set(
                                input,
                                &origin,
                                code,
                                now_browser_pdu::NowBrowserSitePermissionSetting::ASK,
                            );
                        }
                    }
                }
                window.site_prefs.clear();
                window.tab_zoom.clear();
                let note = if !window.profile.guest
                    && let Some(dir) = window.profile.profile_dir.as_deref()
                {
                    match window.site_prefs.save(&SitePrefsStore::path(dir)) {
                        Ok(()) => "Cleared all saved site permissions and zoom levels.",
                        Err(error) => {
                            tracing::warn!(%error, "Failed to save site preferences");
                            "Could not save site preferences to disk."
                        }
                    }
                } else {
                    "Cleared all site permissions and zoom levels for this session."
                };
                window.overlays.settings.refresh_site_prefs(&window.site_prefs)?;
                window.overlays.settings.set_status(note)?;
            }
            OverlayEvent::SaveBookmark { url, title, folder } => {
                let was_shown = window.overlays.bookmarks_bar.is_shown();
                window.bookmarks.upsert(&url, &title, &folder);
                if let Some(dir) = window.profile.profile_dir.as_deref()
                    && let Err(error) = window.bookmarks.save(&BookmarksStore::path(dir))
                {
                    tracing::warn!(%error, "Failed to save bookmarks");
                }
                window.overlays.close_panel()?;
                self.sync_shell(window);
                let now_shown = Self::bookmarks_bar_visible(window);
                if now_shown != was_shown {
                    self.place(surface, window)?;
                    self.request_desktop();
                    self.refresh_prompt(window)?;
                    self.refresh_overlays(window)?;
                } else {
                    window.overlays.bookmarks_bar.refresh(
                        now_shown,
                        self.chrome_top_dips(),
                        window.bookmarks.items(),
                    )?;
                }
                self.sync_new_tab(window)?;
                surface.focus()?;
            }
            OverlayEvent::ToggleBookmarkCurrent => {
                self.open_bookmark_popover(surface, window)?;
            }
            OverlayEvent::RemoveBookmark(url) => {
                let was_shown = window.overlays.bookmarks_bar.is_shown();
                window.bookmarks.remove(&url);
                if let Some(dir) = window.profile.profile_dir.as_deref()
                    && let Err(error) = window.bookmarks.save(&BookmarksStore::path(dir))
                {
                    tracing::warn!(%error, "Failed to save bookmarks");
                }
                if window.overlays.active_panel() == Some(PanelKind::BookmarkPopover) {
                    window.overlays.close_panel()?;
                }
                self.sync_shell(window);
                let now_shown = Self::bookmarks_bar_visible(window);
                if now_shown != was_shown {
                    self.place(surface, window)?;
                    self.request_desktop();
                    self.refresh_prompt(window)?;
                    self.refresh_overlays(window)?;
                } else {
                    window.overlays.bookmarks_bar.refresh(
                        now_shown,
                        self.chrome_top_dips(),
                        window.bookmarks.items(),
                    )?;
                }
                if window.overlays.active_panel() == Some(PanelKind::Bookmarks) {
                    let query = window.overlays.bookmarks.query();
                    let folder = window.overlays.bookmarks.active_folder();
                    let filtered = filter_bookmarks(&window.bookmarks, &query, &folder);
                    let folders = window.bookmarks.folders();
                    window.overlays.bookmarks.refresh_bookmarks(&filtered, &folders)?;
                }
                self.sync_new_tab(window)?;
            }
            OverlayEvent::RemoveHistory(url) => {
                window.history_store.remove(&url);
                if let Some(dir) = window.profile.profile_dir.as_deref()
                    && let Err(error) = window.history_store.save(&HistoryStore::path(dir))
                {
                    tracing::warn!(%error, "Failed to save history");
                }
                let query = window.overlays.history.query();
                let filtered: Vec<_> = window.history_store.search(&query).into_iter().cloned().collect();
                window.overlays.history.refresh_history(&filtered)?;
                self.sync_new_tab(window)?;
            }
            OverlayEvent::FilterBookmarks { query, folder } => {
                let filtered = filter_bookmarks(&window.bookmarks, &query, &folder);
                let folders = window.bookmarks.folders();
                window.overlays.bookmarks.refresh_bookmarks(&filtered, &folders)?;
            }
            OverlayEvent::FilterHistory(query) => {
                let filtered: Vec<_> = window.history_store.search(&query).into_iter().cloned().collect();
                window.overlays.history.refresh_history(&filtered)?;
            }
            OverlayEvent::OpenBookmarksManager => {
                self.handle_chrome_actions(surface, window, vec![ChromeAction::OpenBookmarksManager])?;
            }
            OverlayEvent::OpenClearData => {
                self.handle_chrome_actions(surface, window, vec![ChromeAction::OpenClearData])?;
            }
            OverlayEvent::ClearData(options) => {
                let scope = if window.profile.is_remote() {
                    ClearScope::ClientOnly
                } else {
                    ClearScope::LocalProfile
                };
                let report_text = if let Some(dir) = window.profile.profile_dir.as_deref() {
                    match clear_profile_data(
                        dir,
                        scope,
                        options,
                        &mut window.history_store,
                        &mut window.downloads_store,
                        &mut window.site_prefs,
                    ) {
                        Ok(report) => {
                            if options.history {
                                window.last_recorded.clear();
                            }
                            if options.session {
                                window.session_store.tabs.clear();
                                window.session_store.active_index = 0;
                                window.session_store.closed_tabs.clear();
                                window.chrome.set_closed_tabs(Vec::new());
                                window.startup_plan = StartupPlan::None;
                            }
                            if options.site_prefs {
                                window.tab_zoom.clear();
                                window.overlays.settings.refresh_site_prefs(&window.site_prefs)?;
                            }
                            report.summary()
                        }
                        Err(error) => format!("Failed to clear data: {error}"),
                    }
                } else {
                    if options.history {
                        window.history_store.clear();
                        window.last_recorded.clear();
                    }
                    if options.downloads {
                        window.downloads_store.clear();
                    }
                    if options.session {
                        window.session_store.tabs.clear();
                        window.session_store.active_index = 0;
                        window.session_store.closed_tabs.clear();
                        window.chrome.set_closed_tabs(Vec::new());
                        window.startup_plan = StartupPlan::None;
                    }
                    if options.site_prefs {
                        window.site_prefs.clear();
                        window.tab_zoom.clear();
                        window.overlays.settings.refresh_site_prefs(&window.site_prefs)?;
                    }
                    "Cleared in-memory session data.".to_owned()
                };
                if options.downloads {
                    window
                        .downloads_panel
                        .show(&window.downloads, window.downloads_store.items())?;
                    self.sync_shell(window);
                }
                self.sync_new_tab(window)?;
                window.overlays.clear_data.set_status(&report_text)?;
            }
            OverlayEvent::OpenProfile(name) => {
                if window.profile.is_remote() {
                    window.overlays.profiles.refresh(
                        &self.profile_rows(window),
                        "Start Devolutions Browser with --connect and --profile to open another profile remotely.",
                    )?;
                } else {
                    match window
                        .profile
                        .layout
                        .spawn_window(Some(&name), false, &window.profile.server_target)
                    {
                        Ok(()) => {
                            window.overlays.close_panel()?;
                            surface.focus()?;
                        }
                        Err(error) => window
                            .overlays
                            .profiles
                            .refresh(&self.profile_rows(window), &format!("{error}"))?,
                    }
                }
            }
            OverlayEvent::CreateProfile(name) => {
                let note = if window.profile.is_remote() {
                    match window.profile.layout.create_profile(&name) {
                        Ok(_) => format!(
                            "Created profile \"{name}\". Relaunch with --connect and --profile \"{name}\" to use it."
                        ),
                        Err(error) => format!("{error}"),
                    }
                } else {
                    match window.profile.layout.create_profile(&name).and_then(|_| {
                        window
                            .profile
                            .layout
                            .spawn_window(Some(&name), false, &window.profile.server_target)
                    }) {
                        Ok(()) => format!("Created and opened profile \"{name}\"."),
                        Err(error) => format!("{error}"),
                    }
                };
                let rows = self.profile_rows(window);
                window.overlays.profiles.refresh(&rows, &note)?;
            }
            OverlayEvent::RenameProfile { old, new } => {
                let note = match window.profile.layout.rename_profile(&old, &new) {
                    Ok(()) => format!("Renamed \"{old}\" to \"{new}\"."),
                    Err(error) => format!("{error}"),
                };
                let rows = self.profile_rows(window);
                window.overlays.profiles.refresh(&rows, &note)?;
            }
            OverlayEvent::DeleteProfile(name) => {
                let note = match window.profile.layout.delete_profile(&name) {
                    Ok(()) => format!("Deleted profile \"{name}\"."),
                    Err(error) => format!("{error}"),
                };
                let rows = self.profile_rows(window);
                window.overlays.profiles.refresh(&rows, &note)?;
            }
            OverlayEvent::NewGuestWindow => {
                self.handle_chrome_actions(surface, window, vec![ChromeAction::NewGuestWindow])?;
            }
            OverlayEvent::MenuAction(cmd) => match cmd {
                MenuCommand::NewTab => {
                    let url = window.settings.effective_new_tab_url().map(str::to_owned);
                    let commands: Vec<_> = window.chrome.new_tab_command(url).into_iter().collect();
                    note_user_tab_activity(&mut window.startup_plan, &commands);
                    self.send_commands(commands);
                }
                MenuCommand::NewWindow => {
                    self.handle_chrome_actions(surface, window, vec![ChromeAction::NewWindow])?;
                }
                MenuCommand::NewGuestWindow => {
                    self.handle_chrome_actions(surface, window, vec![ChromeAction::NewGuestWindow])?;
                }
                MenuCommand::ZoomIn => {
                    let commands: Vec<_> = window.chrome.zoom_step_command(1).into_iter().collect();
                    clear_pending_auto_zoom(&mut window.tab_zoom, &commands);
                    self.send_commands(commands);
                }
                MenuCommand::ZoomReset => {
                    let commands: Vec<_> = window.chrome.zoom_step_command(0).into_iter().collect();
                    clear_pending_auto_zoom(&mut window.tab_zoom, &commands);
                    self.send_commands(commands);
                }
                MenuCommand::ZoomOut => {
                    let commands: Vec<_> = window.chrome.zoom_step_command(-1).into_iter().collect();
                    clear_pending_auto_zoom(&mut window.tab_zoom, &commands);
                    self.send_commands(commands);
                }
                MenuCommand::BookmarksManager => {
                    self.handle_chrome_actions(surface, window, vec![ChromeAction::OpenBookmarksManager])?;
                }
                MenuCommand::ToggleBookmarksBar => {
                    self.handle_chrome_actions(surface, window, vec![ChromeAction::ToggleBookmarksBar])?;
                }
                MenuCommand::History => {
                    self.handle_chrome_actions(surface, window, vec![ChromeAction::OpenHistory])?;
                }
                MenuCommand::Downloads => {
                    self.handle_chrome_actions(surface, window, vec![ChromeAction::ToggleDownloads])?;
                }
                MenuCommand::Print => {
                    if let Some(tab) = window.chrome.active_tab() {
                        self.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::PRINT)]);
                    }
                }
                MenuCommand::Find => {
                    self.open_find(window)?;
                }
                MenuCommand::Fullscreen => {
                    self.toggle_browser_fullscreen(surface, window)?;
                }
                MenuCommand::ClearData => {
                    self.handle_chrome_actions(surface, window, vec![ChromeAction::OpenClearData])?;
                }
                MenuCommand::Profiles => {
                    self.handle_chrome_actions(surface, window, vec![ChromeAction::OpenProfiles])?;
                }
                MenuCommand::Settings => {
                    self.handle_chrome_actions(surface, window, vec![ChromeAction::OpenSettings])?;
                }
            },
        }
        self.draw(surface, window)
    }

    /// Shows what changed in the chrome, and names the window after the active tab.
    fn draw(&self, surface: &PixelSurface, chrome: &mut WindowChrome) -> rustolonia::Result<()> {
        if chrome.chrome.shown() {
            for (rect, pixels) in chrome.chrome.render() {
                surface.write_layer(
                    CHROME,
                    i32::try_from(rect.x).unwrap_or(i32::MAX),
                    i32::try_from(rect.y).unwrap_or(i32::MAX),
                    rect.width,
                    rect.height,
                    &pixels,
                    rect.width as usize * 4,
                )?;
            }
        }
        self.animating.store(chrome.chrome.animating(), Ordering::Release);
        self.retitle(chrome)
    }

    fn retitle(&self, chrome: &WindowChrome) -> rustolonia::Result<()> {
        let Some(window) = &chrome.window else {
            return Ok(());
        };
        let full_title = match chrome.chrome.title().filter(|_| chrome.chrome.shown()) {
            Some(tab) => format!("{tab} - {}", chrome.title),
            None => chrome.title.clone(),
        };
        #[cfg(windows)]
        {
            let _ = window;
            set_native_window_title(self.window_handle, &full_title);
            Ok(())
        }
        #[cfg(not(windows))]
        {
            window.set_title(&full_title)
        }
    }

    /// Sends what the user did with the chrome to the server.
    fn send_commands(&self, commands: Vec<now_browser_pdu::NowBrowserTabCommandMsg>) {
        let Some(input) = &self.input else {
            return;
        };
        for command in commands {
            self.link.send(input, command);
        }
    }

    /// The top of the page, in device-independent pixels, below the chrome and optional bookmarks bar.
    fn page_top(&self) -> f64 {
        f64::from(self.top_inset()) / self.metrics.scaling.max(0.1)
    }

    /// Shows the active tab's status text, and keeps the find bar on its tab: another tab becoming active ends it.
    fn refresh_overlays(&self, window: &mut WindowChrome) -> rustolonia::Result<()> {
        let active = window.chrome.active_tab();
        let text = active
            .filter(|_| window.granted.status_text)
            .and_then(|tab| window.status.get(&tab))
            .map_or("", String::as_str);
        window.bubble.show(text)?;
        let indicator = active
            .filter(|_| window.granted.indicators)
            .and_then(|tab| window.indicators.get(&tab))
            .and_then(|(flags, origin)| indicator_summary(*flags, origin));
        window.indicator_badge.show(indicator.as_deref(), self.page_top())?;
        window
            .crashed_tab
            .show(window.chrome.shown() && window.chrome.active_crashed())?;
        if let Some(tab) = window.find.tab()
            && Some(tab) != active
        {
            self.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::STOP_FINDING)]);
            window.find.close()?;
        }
        window.corner.place(self.page_top())
    }

    /// Opens the find bar on the active tab, finding what it holds again.
    fn open_find(&mut self, window: &mut WindowChrome) -> rustolonia::Result<()> {
        let (true, Some(tab)) = (window.granted.find, window.chrome.active_tab()) else {
            return Ok(());
        };
        // Keys held for the page come up there before the find bar takes the keyboard.
        let events = self.keyboard.release_all();
        self.send(events);
        window.find.open(tab)?;
        let query = window.find.query()?;
        if !query.is_empty() {
            self.send_commands(vec![
                NowBrowserTabCommandMsg::new(tab, Command::FIND)
                    .with_value(NowBrowserTabCommandMsg::FIND_FORWARD)
                    .with_text(query),
            ]);
        }
        Ok(())
    }

    /// Does what the user asked of the find bar.
    fn find_event(&self, window: &mut WindowChrome, event: FindEvent) -> rustolonia::Result<()> {
        let Some(tab) = window.find.tab() else {
            return Ok(());
        };
        tracing::debug!(tab, ?event, "Find in page");
        let find = |query: String, value: u32| {
            NowBrowserTabCommandMsg::new(tab, Command::FIND)
                .with_value(value)
                .with_text(query)
        };
        match event {
            FindEvent::Search(query) if query.is_empty() => {
                self.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::STOP_FINDING)]);
                window.find.found(0, 0)?;
            }
            FindEvent::Search(query) => self.send_commands(vec![find(query, NowBrowserTabCommandMsg::FIND_FORWARD)]),
            FindEvent::Next { forward } => {
                let query = window.find.query()?;
                if !query.is_empty() {
                    let way = if forward {
                        NowBrowserTabCommandMsg::FIND_FORWARD
                    } else {
                        0
                    };
                    self.send_commands(vec![find(query, NowBrowserTabCommandMsg::FIND_NEXT | way)]);
                }
            }
            FindEvent::Close => {
                self.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::STOP_FINDING)]);
                window.find.close()?;
                if let Some(surface) = &self.surface {
                    surface.focus()?;
                }
            }
        }
        Ok(())
    }

    /// Asks for the active tab's history behind `button`, whose menu opens once it arrives.
    fn request_history(&self, window: &mut WindowChrome, tab: u32, button: devolutions_browser_chrome::HistoryButton) {
        let Some(input) = &self.input else {
            return;
        };
        window.last_request = window.last_request.wrapping_add(1).max(1);
        window.history_request = Some((window.last_request, button));
        self.link.history(input, window.last_request, tab);
    }

    /// Shows the active tab's first question below the chrome, or hides the card, giving the keyboard back to the page
    /// once no question is left.
    fn refresh_prompt(&self, window: &mut WindowChrome) -> rustolonia::Result<()> {
        let WindowChrome {
            chrome,
            prompts,
            card,
            profile,
            ..
        } = window;
        let Some(card) = card else {
            return Ok(());
        };
        let current = prompts.current(chrome.active_tab(), |tab| chrome.knows_tab(tab));
        let persistence = if profile.profile_dir.is_some() {
            PermissionPersistence::ClientRemembered
        } else {
            PermissionPersistence::ServerOnly
        };
        let top = self.page_top();
        let hidden = current.is_none();
        if card.show(current, persistence, top)?
            && hidden
            && let Some(surface) = &self.surface
        {
            surface.focus()?;
        }
        Ok(())
    }

    /// Answers the question the card shows as `pick` says, and shows the next one.
    fn answer_prompt(&self, window: &mut WindowChrome, pick: Pick) -> rustolonia::Result<()> {
        let Some(picked) = window
            .card
            .as_ref()
            .map(|card| card.picked(pick))
            .transpose()?
            .flatten()
        else {
            return Ok(());
        };
        let (id, choice, typed) = picked;
        if let Some(request) = window.prompts.take(id) {
            if let Some(dir) = window.profile.profile_dir.as_deref()
                && let now_browser_pdu::NowBrowserPromptPayload::Permission { permissions, .. } = &request.payload
            {
                let remembered = match choice {
                    Choice::AllowAlways | Choice::Allow(now_browser_pdu::NowBrowserScope::PERSISTENT) => {
                        Some(SitePermissionDecision::Allow)
                    }
                    Choice::DenyAlways => Some(SitePermissionDecision::Deny),
                    _ => None,
                };
                if let Some(decision) = remembered
                    && window
                        .site_prefs
                        .record_permissions(&request.origin.serialized, permissions, decision)
                {
                    if window.granted.site_permissions
                        && let Some(input) = &self.input
                    {
                        let setting = match decision {
                            SitePermissionDecision::Allow => now_browser_pdu::NowBrowserSitePermissionSetting::ALLOW,
                            SitePermissionDecision::Deny => now_browser_pdu::NowBrowserSitePermissionSetting::BLOCK,
                        };
                        for perm in permissions {
                            self.link
                                .site_permission_set(input, &request.origin.serialized, perm.permission, setting);
                        }
                    }
                    if let Err(error) = window.site_prefs.save(&SitePrefsStore::path(dir)) {
                        tracing::warn!(%error, "Failed to save remembered site permission");
                    }
                }
            }
            let (decision, answer) = prompts::answer(&request, choice, typed);
            tracing::info!(id, ?decision, "Answered a page's question");
            match &self.input {
                Some(input) => self.link.answer(input, id, decision, &answer),
                None => tracing::debug!(id, "The answer has no session to go to"),
            }
        }
        self.refresh_prompt(window)
    }

    /// Takes the window fullscreen with tab `tab`'s page, hiding the chrome, and says so for a few seconds.
    fn enter_fullscreen(
        &mut self,
        surface: &PixelSurface,
        window: &mut WindowChrome,
        tab: u32,
        site: &str,
    ) -> rustolonia::Result<()> {
        let Some(frame) = window.window.clone() else {
            return Ok(());
        };
        if window.fullscreen.is_none() {
            let restore = frame.window_state().unwrap_or(WindowState::Normal);
            window.fullscreen = Some((tab, restore));
            self.set_window_state(WindowState::FullScreen);
        }
        tracing::info!(tab, "Page went fullscreen");
        window.chrome.set_caption_inset(caption_inset_for_fullscreen(true));
        if window.chrome.set_fullscreen(true) {
            self.over_chrome = false;
            self.chrome_keys.clear();
            window.overlays.omnibox.hide()?;
            window.overlays.tooltip.hide()?;
            self.place(surface, window)?;
            self.request_desktop();
        }
        window.hints += 1;
        window.hint.show(Some(site))?;
        if let Some(messages) = self.messages.clone() {
            let hint = window.hints;
            std::thread::spawn(move || {
                std::thread::sleep(FULLSCREEN_HINT);
                let _ = messages.send(Message::HideHint(hint));
            });
        }
        Ok(())
    }

    /// Changes the window's state once the window's state is no longer held, as the change resizes it.
    fn set_window_state(&self, next: WindowState) {
        if let Some(messages) = &self.messages {
            let _ = messages.send(Message::WindowState(next));
        }
    }

    /// Puts the window back as it was before the page went fullscreen.
    fn leave_fullscreen(&mut self, surface: &PixelSurface, window: &mut WindowChrome) -> rustolonia::Result<()> {
        let Some((tab, restore)) = window.fullscreen.take() else {
            return Ok(());
        };
        tracing::info!(tab, "Page left fullscreen");
        window.hint.show(None)?;
        window.chrome.set_caption_inset(caption_inset_for_fullscreen(false));
        self.set_window_state(restore);
        if window.chrome.set_fullscreen(false) {
            self.place(surface, window)?;
            self.request_desktop();
        }
        Ok(())
    }

    fn place_pointer(&self, surface: &PixelSurface) -> rustolonia::Result<()> {
        let Some((width, height, hotspot_x, hotspot_y)) = self.pointer.filter(|_| !self.over_chrome) else {
            return surface.place_layer(POINTER, Placement::Fill, Interpolation::None, 0.0);
        };
        let scaling = self.metrics.scaling.max(0.1);
        surface.place_layer(
            POINTER,
            Placement::Rect {
                x: self.mouse.0 - f64::from(hotspot_x) / scaling,
                y: self.mouse.1 - f64::from(hotspot_y) / scaling,
                width: f64::from(width) / scaling,
                height: f64::from(height) / scaling,
            },
            Interpolation::Default,
            1.0,
        )
    }
}

/// Finds the server to connect to, given the desktop size the window starts at.
pub type Connect = Arc<dyn Fn((u16, u16)) -> anyhow::Result<Host> + Send + Sync>;

/// The smallest desktop the browser server draws.
const MIN_DESKTOP: (u32, u32) = (320, 240);

/// A desktop size both the browser server and the Display Control channel accept: at least 320 x 240, at most
/// 8192 on each side ([MS-RDPEDISP] 2.2.2.2.1), with an even width.
pub fn desktop_size((width, height): (u32, u32)) -> (u16, u16) {
    let clamp = |value: u32, min: u32| u16::try_from(value.clamp(min, 8192)).expect("clamped to 8192");
    (clamp(width, MIN_DESKTOP.0) & !1, clamp(height, MIN_DESKTOP.1))
}

/// Whether the surface has been laid out at a size worth starting a session at; the first sizes arrive before layout.
fn laid_out((width, height): (u32, u32)) -> bool {
    width >= MIN_DESKTOP.0 && height >= MIN_DESKTOP.1
}

/// Builds the window; the session starts once the surface knows its size.
pub fn build(
    scope: &AppScope,
    title: &str,
    icon: Option<&Path>,
    options: Options,
    profile: ProfileContext,
    connect: Connect,
) -> rustolonia::Result<()> {
    let settings = profile
        .profile_dir
        .as_deref()
        .map_or_else(Settings::default, |dir| Settings::load(&Settings::path(dir)));
    let bookmarks = profile
        .profile_dir
        .as_deref()
        .map_or_else(BookmarksStore::default, |dir| {
            BookmarksStore::load(&BookmarksStore::path(dir))
        });
    let history_store = profile
        .profile_dir
        .as_deref()
        .map_or_else(HistoryStore::default, |dir| {
            HistoryStore::load(&HistoryStore::path(dir))
        });
    let downloads_store = profile
        .profile_dir
        .as_deref()
        .map_or_else(DownloadsStore::default, |dir| {
            DownloadsStore::load(&DownloadsStore::path(dir))
        });
    let session_store = profile
        .profile_dir
        .as_deref()
        .map_or_else(SessionStore::default, |dir| {
            SessionStore::load(&SessionStore::path(dir))
        });
    let site_prefs = profile
        .profile_dir
        .as_deref()
        .map_or_else(SitePrefsStore::default, |dir| {
            SitePrefsStore::load(&SitePrefsStore::path(dir))
        });
    let credentials = profile
        .profile_dir
        .as_deref()
        .map_or_else(crate::credentials::CredentialStore::default, |dir| {
            crate::credentials::CredentialStore::load(&crate::credentials::CredentialStore::path(dir))
        });
    let startup_plan = if profile.profile_dir.is_some() {
        let mode = if profile.is_remote() {
            StartupMode::Remote
        } else {
            StartupMode::Local
        };
        plan_startup(&settings, &session_store, mode)
    } else {
        StartupPlan::None
    };

    let state = Arc::new(Mutex::new(State {
        options: Some(options),
        connect: Some(connect),
        link: now::Link::new(
            if options.client_chrome {
                now::CHROME_CAPS
            } else {
                // Tab states still place questions over their tabs.
                now_browser_pdu::NowBrowserTabCaps::STATE
            },
            if options.client_prompts {
                now::PROMPT_CAPS
            } else {
                now_browser_pdu::NowBrowserPromptCaps::empty()
            },
            if options.client_chrome {
                now::DOWNLOAD_CAPS
            } else {
                now_browser_pdu::NowBrowserDownloadCaps::empty()
            },
        ),
        ..State::default()
    }));
    let mut chrome = Chrome::new(1280, 1.0).map_err(|error| {
        tracing::error!(error = format!("{error:#}"), "The chrome could not be drawn");
        rustolonia::Error::InvalidAsyncValue
    })?;
    if !options.client_chrome {
        chrome.set_mode(Mode::Server);
    }
    chrome.set_closed_tabs(session_store.closed_tabs.clone());
    chrome.set_caption_inset(caption_inset_for_fullscreen(false));
    chrome.set_shell(ShellState {
        show_home: settings.show_home_button,
        bookmarked: false,
        show_downloads: !downloads_store.items().is_empty(),
        downloads_active: false,
        show_profile: true,
        new_tab_url: settings.effective_new_tab_url().map(str::to_owned),
    });
    let overlays = {
        let state = Arc::clone(&state);
        let events: Rc<dyn Fn(OverlayEvent)> = Rc::new(move |event| {
            let mut state = state.lock().expect("window state lock poisoned");
            let Some(surface) = state.surface.clone() else {
                return;
            };
            if let Some(Err(error)) = with_chrome(|window| state.handle_overlay_event(&surface, window, event)) {
                tracing::warn!(%error, "Overlay action failed");
            }
        });
        Overlays::new(scope, &profile.layout.root, events)?
    };
    let overlays_root = overlays.root().clone();
    let card = {
        let state = Arc::clone(&state);
        let picked: Rc<dyn Fn(Pick)> = Rc::new(move |pick| {
            let state = state.lock().expect("window state lock poisoned");
            if let Some(Err(error)) = with_chrome(|window| state.answer_prompt(window, pick)) {
                tracing::warn!(%error, "The answer could not be sent");
            }
        });
        Card::new(scope, picked)?
    };
    let card_root = card.root().clone();
    let find = {
        let state = Arc::clone(&state);
        let events: Rc<dyn Fn(FindEvent)> = Rc::new(move |event| {
            let state = state.lock().expect("window state lock poisoned");
            if let Some(Err(error)) = with_chrome(|window| state.find_event(window, event)) {
                tracing::warn!(%error, "Find in page failed");
            }
        });
        FindBar::new(scope, events)?
    };
    let downloads_panel = {
        let state = Arc::clone(&state);
        let act: Rc<dyn Fn(DownloadPanelAction)> = Rc::new(move |action| {
            let state = state.lock().expect("window state lock poisoned");
            match action {
                DownloadPanelAction::Server(id, srv_action) => {
                    tracing::info!(id, action = srv_action.0, "Asked the server to act on a download");
                    if let Some(input) = &state.input {
                        state.link.download(input, id, srv_action);
                    }
                }
                DownloadPanelAction::ClearHistory => {
                    let surface = state.surface.clone();
                    with_chrome(|window| {
                        window.downloads_store.clear();
                        if let Some(dir) = window.profile.profile_dir.as_deref()
                            && let Err(error) = window.downloads_store.save(&DownloadsStore::path(dir))
                        {
                            tracing::warn!(%error, "Failed to save cleared downloads history");
                        }
                        let _ = window
                            .downloads_panel
                            .show(&window.downloads, window.downloads_store.items());
                        state.sync_shell(window);
                        if let Some(surface) = &surface {
                            let _ = state.draw(surface, window);
                        }
                    });
                }
            }
        });
        DownloadsPanel::new(scope, act)?
    };
    let history = {
        let state = Arc::clone(&state);
        let picked: Rc<dyn Fn(i32)> = Rc::new(move |offset| {
            let state = state.lock().expect("window state lock poisoned");
            with_chrome(|window| {
                if let Some(tab) = window.chrome.active_tab() {
                    tracing::info!(tab, offset, "Going through the tab's history");
                    state.send_commands(vec![
                        NowBrowserTabCommandMsg::new(tab, Command::GO_TO_HISTORY_ENTRY)
                            .with_value(offset.cast_unsigned()),
                    ]);
                }
            });
        });
        HistoryMenu::new(scope, picked)?
    };
    let tab_menu = {
        let state = Arc::clone(&state);
        let picked: Rc<dyn Fn(i32)> = Rc::new(move |entry| {
            let mut state = state.lock().expect("window state lock poisoned");
            let surface = state.surface.clone();
            with_chrome(|window| {
                if let Some(menu) = window.tab_menu_target.take() {
                    let entries = menu.entries();
                    if let Some(&chosen) = usize::try_from(entry).ok().and_then(|idx| entries.get(idx)) {
                        tracing::info!(tab = menu.tab, ?chosen, "Picked from a tab's menu");
                        let result = window.chrome.execute_tab_menu(&menu, chosen);
                        note_user_tab_activity(&mut window.startup_plan, &result.commands);
                        state.send_commands(result.commands);
                        if let Some(surface) = &surface
                            && let Err(error) = state.handle_chrome_actions(surface, window, result.actions)
                        {
                            tracing::warn!(%error, "Tab menu action failed");
                        }
                    }
                }
            });
        });
        HistoryMenu::new(scope, picked)?
    };
    let address_menu = {
        let state = Arc::clone(&state);
        let picked: Rc<dyn Fn(i32)> = Rc::new(move |action| {
            let state = state.lock().expect("window state lock poisoned");
            let Some(surface) = state.surface.clone() else {
                return;
            };
            with_chrome(|window| -> rustolonia::Result<()> {
                match action {
                    // Cut
                    0 => {
                        if let Some(cut) = window.chrome.cut_address_selection() {
                            window.copy_address_text(cut);
                            state.refresh_omnibox(window)?;
                        }
                    }
                    // Copy
                    1 => {
                        let text = window
                            .chrome
                            .address_selected_text()
                            .unwrap_or_else(|| window.chrome.address_text().to_owned());
                        if !text.is_empty() {
                            window.copy_address_text(text);
                        }
                    }
                    // Paste
                    2 => {
                        window.request_address_paste(&state, false)?;
                    }
                    // Paste and go
                    3 => {
                        window.request_address_paste(&state, true)?;
                    }
                    // Select all
                    4 => {
                        let _ = window.chrome.key(
                            devolutions_browser_chrome::Key::Character('a'),
                            devolutions_browser_chrome::Modifiers {
                                ctrl: true,
                                shift: false,
                                alt: false,
                                meta: false,
                            },
                        );
                    }
                    _ => {}
                }
                state.draw(&surface, window)
            });
        });
        HistoryMenu::new(scope, picked)?
    };
    // The connection summary is only read.
    let site_info = HistoryMenu::new(scope, Rc::new(|_| {}))?;
    let indicator_badge = IndicatorBadge::new()?;
    let page_context_menu = {
        let state = Arc::clone(&state);
        let on_result: Rc<dyn Fn(u32, Option<u32>)> = Rc::new(move |popup_id, item_id| {
            let state = state.lock().expect("window state lock poisoned");
            if let Some(input) = &state.input {
                match item_id {
                    Some(item_id) => state.link.popup_select(input, popup_id, item_id),
                    None => state.link.popup_cancel(input, popup_id),
                }
            }
        });
        PageContextMenu::new(scope, on_result)?
    };
    let external_handoff = {
        let state = Arc::clone(&state);
        let on_decision: Rc<dyn Fn(u32, now_browser_pdu::NowBrowserExternalKind, String, bool)> =
            Rc::new(move |request_id, kind, url, accepted| {
                let decision = if accepted && launch_handoff_url(kind, &url) {
                    now_browser_pdu::NowBrowserDecision::Allow
                } else {
                    now_browser_pdu::NowBrowserDecision::Deny
                };
                let state = state.lock().expect("window state lock poisoned");
                if let Some(input) = &state.input {
                    state.link.open_external_rsp(input, request_id, decision);
                }
            });
        ExternalHandoffCard::new(scope, on_decision)?
    };
    let cred_save_card = {
        let state = Arc::clone(&state);
        let on_decision: Rc<
            dyn Fn(now_browser_pdu::NowBrowserCredSaveReqMsg, now_browser_pdu::NowBrowserDecision, bool),
        > = Rc::new(move |request, decision, never| {
            let messages = state.lock().expect("window state lock poisoned").messages.clone();
            if let Some(messages) = messages {
                let _ = messages.send(Message::CredSaveDecision {
                    request,
                    decision,
                    never,
                });
            }
        });
        CredSaveCard::new(scope, on_decision)?
    };
    let notification_toast = {
        let state = Arc::clone(&state);
        let on_action: Rc<dyn Fn(now_browser_pdu::now_proto_pdu::NowGuid, u32, bool)> =
            Rc::new(move |id, tab_id, clicked| {
                let state = state.lock().expect("window state lock poisoned");
                if let Some(input) = &state.input {
                    let event = if clicked {
                        now_browser_pdu::NowBrowserNotificationEventKind::CLICKED
                    } else {
                        now_browser_pdu::NowBrowserNotificationEventKind::CLOSED
                    };
                    state.link.notification_event(input, id, event);
                    if clicked && tab_id != 0 {
                        state
                            .link
                            .send(input, NowBrowserTabCommandMsg::new(tab_id, Command::ACTIVATE));
                    }
                }
            });
        NotificationToast::new(scope, on_action)?
    };
    let crashed_tab = {
        let state = Arc::clone(&state);
        let on_reload: Rc<dyn Fn()> = Rc::new(move || {
            let state = state.lock().expect("window state lock poisoned");
            with_chrome(|window| {
                if let Some(tab) = window.chrome.active_tab() {
                    state.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::RELOAD_CRASHED)]);
                }
            });
        });
        CrashedTabCard::new(scope, on_reload)?
    };
    let hint = FullscreenHint::new()?;
    let bubble = StatusBubble::new()?;
    let corner = Corner::new(&find, &downloads_panel)?;
    let (
        bubble_root,
        corner_root,
        hint_root,
        indicator_badge_root,
        external_handoff_root,
        cred_save_card_root,
        notification_toast_root,
        crashed_tab_root,
        page_context_menu_root,
    ) = (
        bubble.root().clone(),
        corner.root().clone(),
        hint.root().clone(),
        indicator_badge.root().clone(),
        external_handoff.root().clone(),
        cred_save_card.root().clone(),
        notification_toast.root().clone(),
        crashed_tab.root().clone(),
        page_context_menu.root().clone(),
    );
    let initial_bounds = profile.window_bounds;
    #[cfg(windows)]
    let clipboard_host = crate::devices::ClipboardHost::new()
        .inspect_err(|error| tracing::warn!(error = format!("{error:#}"), "Clipboard redirection is off"))
        .ok();
    WINDOW_CHROME.set(Some(WindowChrome {
        chrome,
        window: None,
        scope: scope.clone(),
        #[cfg(windows)]
        clipboard_host,
        title: title.to_owned(),
        profile,
        settings,
        bookmarks,
        history_store,
        downloads_store,
        session_store,
        site_prefs,
        credentials,
        client_certs: crate::credentials::ClientCertHost::default(),
        startup_plan,
        joined_existing: false,
        last_recorded: BTreeMap::new(),
        tab_zoom: BTreeMap::new(),
        seen_downloads: BTreeMap::new(),
        omnibox_typed: None,
        overlays,
        prompts: Prompts::default(),
        card: Some(card),
        granted: now::Granted::default(),
        status: BTreeMap::new(),
        indicators: BTreeMap::new(),
        indicator_badge,
        page_context_menu,
        external_handoff,
        cred_save_card,
        notification_toast,
        crashed_tab,
        last_sent_appearance: None,
        site_permissions_request: None,
        omnibox_request: None,
        picker_host: crate::picker::PickerTransferHost::default(),
        push_downloads: crate::picker::PushDownloadHost::default(),
        active_picker: None,
        media_sessions: BTreeMap::new(),
        bubble,
        find,
        downloads: crate::panels::Downloads::default(),
        downloads_panel,
        corner,
        history,
        history_request: None,
        last_request: 0,
        tab_menu,
        tab_menu_target: None,
        address_menu,
        site_info,
        hint,
        fullscreen: None,
        browser_fullscreen: None,
        hints: 0,
        last_strip_click: None,
    }));
    let status = TextBlock::new()?;
    status.set_text("Starting the browser…")?;
    status.set_foreground(Some(Paint::from(Color::rgb(0xFF, 0xFF, 0xFF))))?;
    status.set_vertical_alignment(VerticalAlignment::Center)?;
    status.set_text_wrapping(TextWrapping::Wrap)?;

    let reconnect = Button::new()?;
    reconnect.set_content_text("Reconnect")?;
    reconnect.set_visible(false)?;
    reconnect.set_margin(Thickness::new(12.0, 0.0, 0.0, 0.0))?;
    reconnect.set_vertical_alignment(VerticalAlignment::Center)?;
    {
        let state = Arc::clone(&state);
        let status = status.clone();
        let reconnect_btn = reconnect.clone();
        reconnect.on_click(scope, move |()| {
            let _ = status.set_text("Reconnecting…");
            let _ = reconnect_btn.set_visible(false);
            #[cfg(windows)]
            let clipboard = with_chrome(|window| {
                window.tab_zoom.clear();
                window.seen_downloads.clear();
                window.joined_existing = false;
                if window.profile.profile_dir.is_some() {
                    let mode = if window.profile.is_remote() {
                        StartupMode::Remote
                    } else {
                        StartupMode::Local
                    };
                    window.startup_plan = plan_startup(&window.settings, &window.session_store, mode);
                }
                window
                    .clipboard_host
                    .as_ref()
                    .map(crate::devices::ClipboardHost::session_clipboard)
            })
            .flatten();
            #[cfg(not(windows))]
            with_chrome(|window| {
                window.tab_zoom.clear();
                window.seen_downloads.clear();
                window.joined_existing = false;
                if window.profile.profile_dir.is_some() {
                    let mode = if window.profile.is_remote() {
                        StartupMode::Remote
                    } else {
                        StartupMode::Local
                    };
                    window.startup_plan = plan_startup(&window.settings, &window.session_store, mode);
                }
            });
            let mut state = state.lock().expect("window state lock poisoned");
            state.input = None;
            let mut devices = state.build_devices();
            #[cfg(windows)]
            {
                devices.clipboard = clipboard;
            }
            state.spawn_session(devices);
        })?;
    }

    let banner_row = DockPanel::new()?;
    banner_row.set_last_child_fill(true)?;
    DockPanel::set_dock(&reconnect, Dock::Right)?;
    banner_row.children()?.add(reconnect.clone())?;
    banner_row.children()?.add(status.clone())?;

    // The status floats over the surface, so showing or hiding it never resizes the desktop.
    let banner = Border::new()?;
    banner.set_child(&banner_row)?;
    banner.set_padding(Thickness::uniform(8.0))?;
    banner.set_background(Some(Paint::from(Color::rgb(0, 0, 0))))?;
    banner.set_vertical_alignment(VerticalAlignment::Top)?;
    #[cfg(windows)]
    banner.set_margin(Thickness::new(0.0, TITLEBAR_HEIGHT_DIPS, 0.0, 0.0))?;

    // Window sizes go to a thread that waits for them to settle before resizing the desktop.
    let (resizes, settled) = mpsc::channel::<(u16, u16, u32)>();
    {
        let state = Arc::clone(&state);
        std::thread::spawn(move || {
            while let Ok(mut size) = settled.recv() {
                while let Ok(newer) = settled.recv_timeout(RESIZE_SETTLE) {
                    size = newer;
                }
                let (width, height, scale_factor) = size;
                let mut state = state.lock().expect("window state lock poisoned");
                if !should_send_resize(state.desktop, state.desktop_scale, state.last_desktop_request, size) {
                    continue;
                }
                if let Some(input) = &state.input
                    && input
                        .try_send(RdpInputEvent::Resize {
                            width,
                            height,
                            scale_factor,
                            physical_size: None,
                        })
                        .is_ok()
                {
                    state.last_desktop_request = Some(size);
                    state.desktop_scale = scale_factor;
                }
            }
        });
    }

    let messages = {
        let state = Arc::clone(&state);
        let status = status.clone();
        let reconnect = reconnect.clone();
        let banner = banner.clone();
        scope.channel(move |message: Message| -> rustolonia::Result<()> {
            if let Message::WindowState(next) = message {
                if let Some(frame) = with_chrome(|window| window.window.clone()).flatten() {
                    frame.set_window_state(next)?;
                }
                let surface = state.lock().expect("window state lock poisoned").surface.clone();
                if let Some(surface) = surface {
                    let _ = surface.focus();
                }
                return Ok(());
            }
            if let Message::CloseWindow = message {
                if let Some(frame) = with_chrome(|window| window.window.clone()).flatten() {
                    frame.close()?;
                }
                return Ok(());
            }
            let mut state = state.lock().expect("window state lock poisoned");
            let Some(surface) = state.surface.clone() else {
                return Ok(());
            };
            match message {
                Message::Ready { input, joined_existing } => {
                    state.input = Some(input);
                    with_chrome(|window| {
                        window.joined_existing = joined_existing;
                        if joined_existing {
                            window.startup_plan = StartupPlan::None;
                        }
                        state.maybe_apply_startup(window);
                    });
                }
                Message::Failed(reason) => {
                    status.set_text(&reason)?;
                    reconnect.set_visible(true)?;
                    banner.set_visible(true)?;
                }
                Message::Browser(update) => {
                    with_chrome(|window| -> rustolonia::Result<()> {
                        match update {
                            now::Update::Joined(granted) => {
                                state.chrome_wait_gen = state.chrome_wait_gen.wrapping_add(1);
                                window.chrome.forget_tabs();
                                window.chrome.clear_favicon_images();
                                window.status.clear();
                                window.indicators.clear();
                                window.granted = granted;
                                window.last_sent_appearance = None;
                                window.site_permissions_request = None;
                                let mode = if granted.chrome { Mode::Client } else { Mode::Server };
                                state.set_mode(&surface, window, mode)?;
                                if granted.env_appearance
                                    && let Some(input) = &state.input
                                {
                                    let dark =
                                        resolve_theme(window.settings.theme, window.window.as_ref()) == Theme::Dark;
                                    let (reduced_motion, contrast) = now::detect_host_accessibility();
                                    state.link.env_appearance(input, dark, reduced_motion, contrast);
                                    window.last_sent_appearance = Some((dark, reduced_motion, contrast));
                                }
                                if let Some(input) = &state.input {
                                    let battery = granted.env_power.then(now::detect_host_battery).flatten();
                                    let idle = granted
                                        .env_idle
                                        .then(|| now::detect_host_idle(60_000))
                                        .flatten();
                                    let screens = granted.env_screens.then(|| {
                                        let (phys_w, phys_h) = state.metrics.physical_size();
                                        #[expect(
                                            clippy::cast_possible_truncation,
                                            clippy::cast_sign_loss,
                                            reason = "scaling is 1 to 4"
                                        )]
                                        let scale_percent = (state.metrics.scaling * 100.0).round() as u32;
                                        vec![now_browser_pdu::NowBrowserScreenInfo {
                                            bounds: now_browser_pdu::NowBrowserRect::new(0, 0, phys_w, phys_h),
                                            work_area: now_browser_pdu::NowBrowserRect::new(0, 0, phys_w, phys_h),
                                            scale_percent,
                                            flags: now_browser_pdu::NowBrowserScreenFlags::PRIMARY,
                                            label: "Primary".to_owned(),
                                        }]
                                    });
                                    state.link.env_telemetry(input, battery, idle, screens.as_deref());
                                }
                                state.maybe_apply_startup(window);
                            }
                            now::Update::Gone => {
                                // The server takes back the questions it handed over, and the rest.
                                window.prompts.clear();
                                window.granted = now::Granted::default();
                                window.status.clear();
                                window.indicators.clear();
                                window.last_sent_appearance = None;
                                window.site_permissions_request = None;
                                window.omnibox_request = None;
                                window.picker_host.clear();
                                window.push_downloads.clear();
                                window.credentials.clear_active_forms();
                                window.client_certs.clear();
                                window.media_sessions.clear();
                                window.active_picker = None;
                                window.tab_zoom.clear();
                                window.seen_downloads.clear();
                                window.chrome.clear_favicon_images();
                                window.page_context_menu.hide()?;
                                window.external_handoff.clear()?;
                                window.cred_save_card.clear()?;
                                window.notification_toast.clear()?;
                                window.crashed_tab.show(false)?;
                                window.overlays.tooltip.hide()?;
                                window.find.close()?;
                                window.downloads.clear();
                                window.downloads_panel.close()?;
                                window.overlays.omnibox.hide()?;
                                window.history_request = None;
                                state.leave_fullscreen(&surface, window)?;
                                // During an RDP reactivation the DVC briefly closes and reopens; keep client chrome
                                // mounted in `Mode::Waiting` so the toolbar doesn't flicker or bounce desktop height,
                                // and fall back to `Mode::Server` only if the channel stays gone past `CHROME_WAIT`.
                                if state.options.is_some_and(|options| options.client_chrome) && state.input.is_some() {
                                    state.set_mode(&surface, window, Mode::Waiting)?;
                                    state.schedule_chrome_timeout();
                                } else {
                                    state.set_mode(&surface, window, Mode::Server)?;
                                }
                            }
                            now::Update::StatusText { tab, text } => {
                                if text.is_empty() {
                                    window.status.remove(&tab);
                                } else {
                                    window.status.insert(tab, text);
                                }
                            }
                            now::Update::Found(found) => {
                                if window.find.tab() == Some(found.tab_id) {
                                    window.find.found(found.matches, found.active_ordinal)?;
                                }
                            }
                            now::Update::History(response) => {
                                tracing::debug!(request = response.request_id(), awaited = ?window.history_request, "History");
                                if let Some((id, button)) = window.history_request
                                    && id == response.request_id()
                                {
                                    window.history_request = None;
                                    match response.to_result() {
                                        Ok(()) => window
                                            .history
                                            .open(surface.control(), &history_entries(&response, button))?,
                                        Err(error) => tracing::debug!(%error, "The tab has no history to show"),
                                    }
                                }
                            }
                            now::Update::Download(download) => {
                                let previous_state = window.seen_downloads.insert(download.download_id, download.state);
                                let outcome = match download.state {
                                    now_browser_pdu::NowBrowserDownloadState::COMPLETE => Some("completed"),
                                    now_browser_pdu::NowBrowserDownloadState::CANCELLED => Some("cancelled"),
                                    now_browser_pdu::NowBrowserDownloadState::FAILED => Some("failed"),
                                    _ => None,
                                };
                                if let Some(outcome) = outcome {
                                    let total = download.known_total().unwrap_or(download.received);
                                    let transitioned_to_terminal = previous_state.is_some_and(|prev| {
                                        !matches!(
                                            prev,
                                            now_browser_pdu::NowBrowserDownloadState::COMPLETE
                                                | now_browser_pdu::NowBrowserDownloadState::CANCELLED
                                                | now_browser_pdu::NowBrowserDownloadState::FAILED
                                        )
                                    });
                                    let first_seen_and_new = previous_state.is_none()
                                        && !window.downloads_store.matches_recent(
                                            &download.file_name,
                                            outcome,
                                            download.received,
                                            total,
                                        );
                                    if transitioned_to_terminal || first_seen_and_new {
                                        window.downloads_store.record(
                                            &download.file_name,
                                            &download.origin.display,
                                            outcome,
                                            download.received,
                                            total,
                                        );
                                        if !window.profile.guest
                                            && let Some(dir) = window.profile.profile_dir.as_deref()
                                            && let Err(error) =
                                                window.downloads_store.save(&DownloadsStore::path(dir))
                                        {
                                            tracing::warn!(%error, "Failed to save downloads history");
                                        }
                                    }
                                }
                                window.downloads.update(*download);
                                window
                                    .downloads_panel
                                    .show(&window.downloads, window.downloads_store.items())?;
                                state.sync_shell(window);
                            }
                            now::Update::DownloadGone(id) => {
                                window.seen_downloads.remove(&id);
                                window.downloads.remove(id);
                                window
                                    .downloads_panel
                                    .show(&window.downloads, window.downloads_store.items())?;
                                state.sync_shell(window);
                            }
                            now::Update::Tab(tab) => {
                                let tab_id = tab.context.tab_id;
                                let zoom_changed =
                                    tab.changed.contains(now_browser_pdu::NowBrowserTabChanged::ZOOM);
                                window.chrome.tab(tab);
                                state.sync_shell(window);
                                state.maybe_apply_startup(window);
                                state.sync_tab_zoom(window, tab_id, zoom_changed);
                                state.record_history_and_session(window);
                                state.sync_new_tab(window)?;
                                // Another tab becoming active ends the fullscreen of the page that took it.
                                if let Some((shown, _)) = window.fullscreen
                                    && window.chrome.active_tab().is_some_and(|active| active != shown)
                                {
                                    state.leave_fullscreen(&surface, window)?;
                                }
                            }
                            now::Update::Closed(id) => {
                                window.status.remove(&id);
                                window.indicators.remove(&id);
                                window.last_recorded.remove(&id);
                                window.tab_zoom.remove(&id);
                                window.chrome.closed(id);
                                state.sync_shell(window);
                                state.record_history_and_session(window);
                                state.sync_new_tab(window)?;
                                if window.fullscreen.is_some_and(|(tab, _)| tab == id) {
                                    state.leave_fullscreen(&surface, window)?;
                                }
                            }
                            now::Update::Fullscreen { tab, entered, origin } => {
                                if entered && window.granted.fullscreen && window.chrome.active_tab() == Some(tab) {
                                    state.enter_fullscreen(&surface, window, tab, &origin)?;
                                } else if !entered && window.fullscreen.is_some_and(|(shown, _)| shown == tab) {
                                    state.leave_fullscreen(&surface, window)?;
                                }
                            }
                            now::Update::Indicators(indicators) => {
                                if indicators.in_use.is_empty() {
                                    window.indicators.remove(&indicators.context.tab_id);
                                } else {
                                    window.indicators.insert(
                                        indicators.context.tab_id,
                                        (indicators.in_use, indicators.origin.display),
                                    );
                                }
                            }
                            now::Update::PopupShow(popup) => {
                                let allowed = (popup.kind == now_browser_pdu::NowBrowserPopupKind::CONTEXT_MENU
                                    && window.granted.context_menu)
                                    || (popup.kind == now_browser_pdu::NowBrowserPopupKind::AUTOFILL
                                        && window.granted.autofill_popup);
                                if !allowed {
                                    if let Some(input) = &state.input {
                                        state.link.popup_cancel(input, popup.popup_id);
                                    }
                                } else {
                                    let scaling = state.metrics.scaling.max(0.1);
                                    let (area_w, area_h) = state.desktop_area();
                                    let x_dip = if state.desktop.0 > 0 {
                                        f64::from(popup.anchor.x) * f64::from(area_w)
                                            / f64::from(state.desktop.0)
                                            / scaling
                                    } else {
                                        f64::from(popup.anchor.x) / scaling
                                    };
                                    let y_dip = state.page_top()
                                        + if state.desktop.1 > 0 {
                                            f64::from(popup.anchor.y) * f64::from(area_h)
                                                / f64::from(state.desktop.1)
                                                / scaling
                                        } else {
                                            f64::from(popup.anchor.y) / scaling
                                        };
                                    if let Some(prev_id) = window.page_context_menu.dismiss()?
                                        && let Some(input) = &state.input
                                    {
                                        state.link.popup_cancel(input, prev_id);
                                    }
                                    if !window.page_context_menu.show(
                                        &popup,
                                        x_dip,
                                        y_dip,
                                        state.metrics.width,
                                        state.metrics.height,
                                    )? && let Some(input) = &state.input
                                    {
                                        state.link.popup_cancel(input, popup.popup_id);
                                    }
                                }
                            }
                            now::Update::PopupHide(popup_id) => {
                                window.page_context_menu.hide_if(popup_id)?;
                            }
                            now::Update::Tooltip { tab, text, anchor } => {
                                if window.granted.tooltip
                                    && window.chrome.active_tab() == Some(tab)
                                    && !state.over_chrome
                                {
                                    if text.is_empty() {
                                        window.overlays.tooltip.hide()?;
                                    } else {
                                        let scaling = state.metrics.scaling.max(0.1);
                                        let (area_w, area_h) = state.desktop_area();
                                        let (x_dip, y_dip) = if anchor.x == 0 && anchor.y == 0 {
                                            state.mouse
                                        } else {
                                            let x = if state.desktop.0 > 0 {
                                                f64::from(anchor.x) * f64::from(area_w)
                                                    / f64::from(state.desktop.0)
                                                    / scaling
                                            } else {
                                                f64::from(anchor.x) / scaling
                                            };
                                            let y = state.page_top()
                                                + if state.desktop.1 > 0 {
                                                    f64::from(anchor.y) * f64::from(area_h)
                                                        / f64::from(state.desktop.1)
                                                        / scaling
                                                } else {
                                                    f64::from(anchor.y) / scaling
                                                };
                                            (x, y)
                                        };
                                        window.overlays.tooltip.show(
                                            Some(&text),
                                            x_dip,
                                            y_dip,
                                            state.metrics.width,
                                        )?;
                                    }
                                }
                            }
                            now::Update::ImagePut(image) => {
                                if window.granted.images {
                                    window.chrome.put_favicon_image(image.image_id, &image.data);
                                }
                            }
                            now::Update::ImageDelete(image_id) => {
                                window.chrome.delete_favicon_image(image_id);
                            }
                            now::Update::OpenExternal(request) => {
                                let allowed_kind = if request.kind == now_browser_pdu::NowBrowserExternalKind::CLIENT_BROWSER {
                                    window.granted.client_browser_handoff
                                } else {
                                    window.granted.external_handoff
                                };
                                if !allowed_kind || !is_safe_handoff_url(request.kind, &request.url) {
                                    if let Some(input) = &state.input {
                                        state.link.open_external_rsp(
                                            input,
                                            request.request_id,
                                            now_browser_pdu::NowBrowserDecision::Deny,
                                        );
                                    }
                                } else {
                                    if let Some(prev_id) = window.external_handoff.show(&request, state.page_top())?
                                        && let Some(input) = &state.input
                                    {
                                        state.link.open_external_rsp(
                                            input,
                                            prev_id,
                                            now_browser_pdu::NowBrowserDecision::Deny,
                                        );
                                    }
                                }
                            }
                            now::Update::NotificationShow(notification) => {
                                if window.granted.notifications {
                                    window.notification_toast.show(&notification)?;
                                }
                            }
                            now::Update::NotificationClose(id) => {
                                window.notification_toast.close_if(id)?;
                            }
                            now::Update::TextState(text_state) => {
                                tracing::trace!(
                                    tab = text_state.context.tab_id,
                                    focused = text_state.flags.contains(now_browser_pdu::NowBrowserTextFlags::FOCUSED),
                                    caret = ?text_state.caret_rect,
                                    "Received IME text state"
                                );
                            }
                            now::Update::SitePermissions(response) => {
                                if let Some((id, base_summary)) = window.site_permissions_request.as_ref()
                                    && *id == response.request_id()
                                {
                                    let base = base_summary.clone();
                                    window.site_permissions_request = None;
                                    if response.to_result().is_ok() && !response.entries().is_empty() {
                                        let mut lines = vec![base, String::new(), "Site permissions:".to_owned()];
                                        for entry in response.entries() {
                                            let state_label = match entry.setting {
                                                now_browser_pdu::NowBrowserSitePermissionSetting::ALLOW => "Allowed",
                                                now_browser_pdu::NowBrowserSitePermissionSetting::BLOCK => "Blocked",
                                                _ => "Ask",
                                            };
                                            let suffix = if entry
                                                .flags
                                                .contains(now_browser_pdu::NowBrowserSitePermissionFlags::POLICY)
                                            {
                                                " (policy)"
                                            } else {
                                                ""
                                            };
                                            lines.push(format!("• {}: {state_label}{suffix}", entry.label));
                                        }
                                        let full = lines.join("\n");
                                        window.site_info.open_wrapped(surface.control(), &full, 420.0)?;
                                    }
                                }
                            }
                            now::Update::Omnibox(result) => {
                                if let Some((req_id, query)) = window.omnibox_request.as_ref()
                                    && *req_id == result.request_id
                                    && window.chrome.shown()
                                    && window.chrome.takes_keys()
                                    && !window.overlays.omnibox.has_selection()
                                {
                                    let local = omnibox::suggest(
                                        query,
                                        &window.bookmarks,
                                        &window.history_store,
                                        &window.settings,
                                        8,
                                    );
                                    let merged = omnibox::merge_server_suggestions(local, &result.suggestions, 8);
                                    if !merged.is_empty() {
                                        window.overlays.omnibox.show(&merged, state.chrome_top_dips())?;
                                    }
                                }
                            }
                            now::Update::PickerReq(req) => {
                                let picker_id = req.picker_id;
                                let Some(frame) = window.window.clone() else {
                                    if let Some(input) = &state.input
                                        && let Ok(rsp) = now_browser_pdu::NowBrowserPickerRspMsg::new(
                                            picker_id,
                                            now_browser_pdu::NowBrowserDecision::Dismiss,
                                            &now_browser_pdu::NowBrowserPickerAnswer::Empty,
                                        )
                                    {
                                        state.link.picker_rsp(input, rsp);
                                    }
                                    return Ok(());
                                };
                                let Some(messages) = state.messages.clone() else {
                                    return Ok(());
                                };
                                let started = match &req.payload {
                                    now_browser_pdu::NowBrowserPickerReqPayload::FileOpen(file_req)
                                        if window.granted.file_picker =>
                                    {
                                        let opts = crate::picker::open_file_options(file_req);
                                        window
                                            .scope
                                            .open_file_picker(&frame, &opts)
                                            .ok()
                                            .map(|op| (op, PickerDoneKind::Open))
                                    }
                                    now_browser_pdu::NowBrowserPickerReqPayload::FolderOpen(file_req)
                                        if window.granted.folder_picker =>
                                    {
                                        let opts = crate::picker::open_folder_options(file_req);
                                        window
                                            .scope
                                            .open_folder_picker(&frame, &opts)
                                            .ok()
                                            .map(|op| (op, PickerDoneKind::Folder))
                                    }
                                    now_browser_pdu::NowBrowserPickerReqPayload::FileSave(file_req)
                                        if window.granted.file_save =>
                                    {
                                        let opts = crate::picker::save_file_options(file_req);
                                        window
                                            .scope
                                            .save_file_picker(&frame, &opts)
                                            .ok()
                                            .map(|op| (op, PickerDoneKind::Save))
                                    }
                                    _ => None,
                                };
                                if let Some((op, kind)) = started {
                                    window.active_picker = Some(picker_id);
                                    let _ = window.scope.spawn_local(async move {
                                        let paths = match op.await {
                                            Ok(rustolonia::storage::PickerOutcome::Selected(items)) => {
                                                let local: Vec<PathBuf> = items
                                                    .into_iter()
                                                    .filter_map(|item| item.local_path().map(Path::to_path_buf))
                                                    .collect();
                                                (!local.is_empty()).then_some(local)
                                            }
                                            Ok(rustolonia::storage::PickerOutcome::Cancelled) | Err(_) => None,
                                        };
                                        let _ = messages.send(Message::PickerDone {
                                            picker_id,
                                            kind,
                                            paths,
                                        });
                                    });
                                } else if let Some(input) = &state.input
                                    && let Ok(rsp) = now_browser_pdu::NowBrowserPickerRspMsg::new(
                                        picker_id,
                                        now_browser_pdu::NowBrowserDecision::Dismiss,
                                        &now_browser_pdu::NowBrowserPickerAnswer::Empty,
                                    )
                                {
                                    state.link.picker_rsp(input, rsp);
                                }
                            }
                            now::Update::PickerCancel(picker_id) => {
                                if window.active_picker == Some(picker_id) {
                                    window.active_picker = None;
                                }
                            }
                            now::Update::TransferReadReq(req) => {
                                let rsp = window.picker_host.handle_read_req(&req);
                                if let Some(input) = &state.input {
                                    state.link.transfer_read_rsp(input, rsp);
                                }
                            }
                            now::Update::TransferWriteReq(req) => {
                                let rsp = window.picker_host.handle_write_req(&req);
                                if let Some(input) = &state.input {
                                    state.link.transfer_write_rsp(input, rsp);
                                }
                            }
                            now::Update::TransferCommitReq(req) => {
                                let rsp = window.picker_host.handle_commit_req(&req);
                                if let Some(input) = &state.input {
                                    state.link.transfer_commit_rsp(input, rsp);
                                }
                            }
                            now::Update::TransferOpen(open) => {
                                if window.granted.transfer_push {
                                    match window.push_downloads.handle_open(&open) {
                                        Ok(credit) => {
                                            if let Some(input) = &state.input {
                                                state.link.transfer_credit(input, credit);
                                            }
                                        }
                                        Err(close) => {
                                            if let Some(input) = &state.input {
                                                state.link.transfer_close(input, close);
                                            }
                                        }
                                    }
                                }
                            }
                            now::Update::TransferPush(push) => match window.push_downloads.handle_push(&push) {
                                crate::picker::PushOutcome::Continue { credit } => {
                                    if let (Some(credit), Some(input)) = (credit, &state.input) {
                                        state.link.transfer_credit(input, credit);
                                    }
                                }
                                crate::picker::PushOutcome::Completed {
                                    original_name,
                                    final_path,
                                    close,
                                } => {
                                    tracing::info!(path = %final_path.display(), "Completed DVC pushed download");
                                    crate::panels::register_downloaded_path(&original_name, final_path);
                                    if let Some(input) = &state.input {
                                        state.link.transfer_close(input, close);
                                    }
                                }
                                crate::picker::PushOutcome::Failed { close } => {
                                    if let Some(input) = &state.input {
                                        state.link.transfer_close(input, close);
                                    }
                                }
                            },
                            now::Update::TransferClose { stream_id, commit } => {
                                window.picker_host.close_stream_with_commit(stream_id, commit);
                                window.push_downloads.close_stream(stream_id);
                            }
                            now::Update::MediaSession(session) => {
                                tracing::debug!(
                                    tab = session.tab_id,
                                    title = %session.title,
                                    playback = session.playback.0,
                                    "Received media session update"
                                );
                                window.media_sessions.insert(session.tab_id, *session);
                            }
                            now::Update::MediaCleared(tab_id) => {
                                tracing::debug!(tab = tab_id, "Media session cleared");
                                window.media_sessions.remove(&tab_id);
                            }
                            now::Update::CredForm(form) => {
                                if window.granted.cred_passwords {
                                    let suggestions = window.credentials.on_cred_form(*form);
                                    if let Some(input) = &state.input {
                                        state.link.cred_suggestions(input, suggestions);
                                    }
                                }
                            }
                            now::Update::CredFillReq(req) => {
                                if window.granted.cred_passwords {
                                    let rsp = window.credentials.handle_fill_req(&req);
                                    if let Some(input) = &state.input {
                                        state.link.cred_fill_rsp(input, rsp);
                                    }
                                }
                            }
                            now::Update::CredSaveReq(req) => {
                                if !window.granted.cred_save || window.profile.profile_dir.is_none() {
                                    if let Some(input) = &state.input {
                                        state.link.cred_save_rsp(
                                            input,
                                            now_browser_pdu::NowBrowserCredSaveRspMsg::new(
                                                req.request_id,
                                                now_browser_pdu::NowBrowserDecision::Dismiss,
                                                false,
                                            ),
                                        );
                                    }
                                } else if window.credentials.is_never_origin(&req.origin) {
                                    if let Some(input) = &state.input {
                                        state.link.cred_save_rsp(
                                            input,
                                            now_browser_pdu::NowBrowserCredSaveRspMsg::new(
                                                req.request_id,
                                                now_browser_pdu::NowBrowserDecision::Deny,
                                                true,
                                            ),
                                        );
                                    }
                                } else if let Some(replaced) = window.cred_save_card.show(*req, state.page_top())?
                                    && let Some(input) = &state.input
                                {
                                    state.link.cred_save_rsp(
                                        input,
                                        now_browser_pdu::NowBrowserCredSaveRspMsg::new(
                                            replaced.request_id,
                                            now_browser_pdu::NowBrowserDecision::Dismiss,
                                            false,
                                        ),
                                    );
                                }
                            }
                            now::Update::CertSelectReq(req) => {
                                let rsp = window.client_certs.handle_select_req(&req);
                                if let Some(input) = &state.input {
                                    state.link.cert_select_rsp(input, rsp);
                                }
                            }
                            now::Update::CertSignReq(req) => {
                                let rsp = window.client_certs.handle_sign_req(&req);
                                if let Some(input) = &state.input {
                                    state.link.cert_sign_rsp(input, rsp);
                                }
                            }
                            now::Update::CertRelease(key_id) => {
                                window.client_certs.release_key(key_id);
                            }
                            now::Update::Resync => {
                                window.chrome.forget_tabs();
                                window.chrome.clear_favicon_images();
                                window.status.clear();
                                window.indicators.clear();
                                window.media_sessions.clear();
                                window.notification_toast.clear()?;
                                window.overlays.tooltip.hide()?;
                                if let Some(popup_id) = window.page_context_menu.dismiss()?
                                    && let Some(input) = &state.input
                                {
                                    state.link.popup_cancel(input, popup_id);
                                }
                                window.crashed_tab.show(false)?;
                                window.tab_zoom.clear();
                            }
                            now::Update::Prompt(request) => {
                                let auto_choice = if window.profile.profile_dir.is_some()
                                    && let now_browser_pdu::NowBrowserPromptPayload::Permission { permissions, .. } =
                                        &request.payload
                                {
                                    window
                                        .site_prefs
                                        .permission_decision(&request.origin.serialized, permissions)
                                        .map(|saved| match saved {
                                            SitePermissionDecision::Allow => Choice::AllowAlways,
                                            SitePermissionDecision::Deny => Choice::DenyAlways,
                                        })
                                } else {
                                    None
                                };
                                if let Some(choice) = auto_choice {
                                    let (decision, answer) = prompts::answer(&request, choice, Typed::Nothing);
                                    tracing::info!(
                                        id = request.request_id,
                                        origin = request.origin.serialized,
                                        ?decision,
                                        "Auto-answered permission from saved client site preferences"
                                    );
                                    if let Some(input) = &state.input {
                                        state.link.answer(input, request.request_id, decision, &answer);
                                    }
                                } else {
                                    tracing::info!(
                                        id = request.request_id,
                                        tab = request.context.tab_id,
                                        "A page asks a question"
                                    );
                                    window.prompts.add(*request);
                                }
                            }
                            now::Update::PromptGone(id) => {
                                window.prompts.take(id);
                            }
                        }
                        state.refresh_prompt(window)?;
                        state.refresh_overlays(window)?;
                        state.draw(&surface, window)
                    })
                    .transpose()?;
                }
                Message::ChromeTimeout(generation) => {
                    if state.chrome_wait_gen == generation {
                        with_chrome(|window| -> rustolonia::Result<()> {
                            if window.chrome.mode() == Mode::Waiting {
                                tracing::info!("The server did not take the chrome; it draws its own");
                                state.set_mode(&surface, window, Mode::Server)?;
                            }
                            Ok(())
                        })
                        .transpose()?;
                    }
                }
                // Taken before the state is locked.
                Message::SystemThemeChanged => {
                    with_chrome(|wc| {
                        if wc.settings.theme == ThemeMode::System {
                            state.apply_theme(&surface, wc)
                        } else {
                            Ok(())
                        }
                    })
                    .transpose()?;
                }
                Message::WindowState(_) | Message::CloseWindow => {}
                Message::PickerDone {
                    picker_id,
                    kind,
                    paths,
                } => {
                    with_chrome(|window| {
                        if window.active_picker != Some(picker_id) {
                            return;
                        }
                        window.active_picker = None;
                        let Some(input) = &state.input else {
                            return;
                        };
                        match (kind, paths) {
                            (PickerDoneKind::Save, Some(mut paths)) if !paths.is_empty() => {
                                let path = paths.remove(0);
                                let (open_msg, rsp) = window.picker_host.register_save_path(picker_id, path);
                                state.link.transfer_open(input, open_msg);
                                state.link.picker_rsp(input, rsp);
                            }
                            (PickerDoneKind::Open | PickerDoneKind::Folder, Some(paths)) => {
                                let max_message_size = state.link.max_message_size();
                                let folder_mode = kind == PickerDoneKind::Folder;
                                let (opens, batches, rsp) = window.picker_host.register_picked_paths(
                                    picker_id,
                                    &paths,
                                    folder_mode,
                                    max_message_size,
                                );
                                for open_msg in opens {
                                    state.link.transfer_open(input, open_msg);
                                }
                                for batch in batches {
                                    state.link.picker_files(input, batch);
                                }
                                state.link.picker_rsp(input, rsp);
                            }
                            _ => {
                                if let Ok(rsp) = now_browser_pdu::NowBrowserPickerRspMsg::new(
                                    picker_id,
                                    now_browser_pdu::NowBrowserDecision::Dismiss,
                                    &now_browser_pdu::NowBrowserPickerAnswer::Empty,
                                ) {
                                    state.link.picker_rsp(input, rsp);
                                }
                            }
                        }
                    });
                }
                Message::CredSaveDecision {
                    request,
                    decision,
                    never,
                } => {
                    with_chrome(|window| {
                        let rsp = window.credentials.apply_save_decision(&request, decision, never);
                        if let Some(dir) = window.profile.profile_dir.as_deref()
                            && let Err(error) =
                                window.credentials.save(&crate::credentials::CredentialStore::path(dir))
                        {
                            tracing::warn!(%error, "Could not persist saved credentials");
                        }
                        if let Some(input) = &state.input {
                            state.link.cred_save_rsp(input, rsp);
                        }
                    });
                }
                #[cfg(not(windows))]
                Message::PasteAddress { text, go } => {
                    with_chrome(|window| -> rustolonia::Result<()> {
                        window.apply_address_paste(&state, &text, go)?;
                        state.draw(&surface, window)
                    })
                    .transpose()?;
                }
                Message::HideHint(hint) => {
                    with_chrome(|window| {
                        if window.hints == hint {
                            window.hint.show(None)?;
                        }
                        rustolonia::Result::Ok(())
                    })
                    .transpose()?;
                }
                Message::Tick => {
                    with_chrome(|window| {
                        window.chrome.animate();
                        state.draw(&surface, window)
                    })
                    .transpose()?;
                }
                Message::Session(event) => match event {
                    Event::Connected => {
                        reconnect.set_visible(false)?;
                        banner.set_visible(false)?;
                    }
                    Event::Ended(reason) => {
                        state.input = None;
                        state.desktop = (0, 0);
                        state.last_desktop_request = None;
                        with_chrome(|window| -> rustolonia::Result<()> {
                            #[cfg(windows)]
                            if let Some(host) = &window.clipboard_host {
                                host.detach();
                            }
                            window.prompts.clear();
                            state.refresh_prompt(window)?;
                            window.picker_host.clear();
                            window.push_downloads.clear();
                            window.credentials.clear_active_forms();
                            window.client_certs.clear();
                            window.media_sessions.clear();
                            window.active_picker = None;
                            window.page_context_menu.hide()?;
                            window.external_handoff.clear()?;
                            window.cred_save_card.clear()?;
                            window.notification_toast.clear()?;
                            window.crashed_tab.show(false)?;
                            window.overlays.tooltip.hide()?;
                            window.site_permissions_request = None;
                            window.omnibox_request = None;
                            Ok(())
                        })
                        .transpose()?;
                        status.set_text(&reason)?;
                        reconnect.set_visible(true)?;
                        banner.set_visible(true)?;
                    }
                    Event::Frame {
                        desktop_width,
                        desktop_height,
                        x,
                        y,
                        width,
                        height,
                        pixels,
                    } => {
                        if state.desktop != (desktop_width, desktop_height) {
                            state.desktop = (desktop_width, desktop_height);
                            surface.set_layer(DESKTOP, desktop_width, desktop_height, PixelFormat::Bgra8)?;
                            // A layer is placed once it exists.
                            state.place_desktop(&surface)?;
                        }
                        let stride = usize::try_from(width).expect("u32 fits usize") * 4;
                        surface.write_layer(DESKTOP, x, y, width, height, &pixels, stride)?;
                    }
                    Event::Pointer(Some(Pointer {
                        width,
                        height,
                        hotspot_x,
                        hotspot_y,
                        pixels,
                    })) => {
                        surface.set_layer_pixels(POINTER, width, height, PixelFormat::Rgba8, &pixels)?;
                        state.pointer = Some((width, height, hotspot_x, hotspot_y));
                        if !state.over_chrome {
                            surface.set_cursor(Cursor::None)?;
                        }
                        state.place_pointer(&surface)?;
                    }
                    Event::Pointer(None) => {
                        state.pointer = None;
                        if !state.over_chrome {
                            surface.set_cursor(Cursor::Arrow)?;
                        }
                        state.place_pointer(&surface)?;
                    }
                    Event::PointerHidden => {
                        state.pointer = None;
                        if !state.over_chrome {
                            surface.set_cursor(Cursor::None)?;
                        }
                        state.place_pointer(&surface)?;
                    }
                },
            }
            Ok(())
        })
    };

    // The chrome's loading indicators move while a tab loads.
    {
        let animating = Arc::clone(&state.lock().expect("window state lock poisoned").animating);
        let messages = messages.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(CHROME_FRAME);
                if animating.load(Ordering::Acquire) && messages.send(Message::Tick).is_err() {
                    break;
                }
            }
        });
    }

    {
        let mut state = state.lock().expect("window state lock poisoned");
        state.resizes = Some(resizes);
        state.messages = Some(messages.clone());
    }

    let surface = {
        let state = Arc::clone(&state);
        #[cfg(windows)]
        let ui_context = rustolonia::AppContext::clone(scope);
        scope.create_pixel_surface(move |input| {
            let mut state = state.lock().expect("window state lock poisoned");
            let Some(surface) = state.surface.clone() else {
                return Ok(false);
            };
            match input {
                SurfaceInput::Resize(metrics) => {
                    state.metrics = *metrics;
                    if !state.started && !laid_out(metrics.physical_size()) {
                        return Ok(true);
                    }
                    with_chrome(|window| state.place(&surface, window)).transpose()?;
                    if !state.started {
                        state.started = true;
                        let mut devices = state.build_devices();
                        #[cfg(windows)]
                        {
                            devices.clipboard = with_chrome(|window| {
                                window
                                    .clipboard_host
                                    .as_ref()
                                    .map(crate::devices::ClipboardHost::session_clipboard)
                            })
                            .flatten();
                        }
                        state.spawn_session(devices);
                    } else {
                        state.request_desktop();
                    }
                    Ok(true)
                }
                SurfaceInput::Pointer(pointer) => {
                    let outcome = with_chrome(|window| chrome_pointer(&mut state, &surface, window, pointer))
                        .transpose()?
                        .unwrap_or(ChromePointer::Ignored);
                    match outcome {
                        ChromePointer::Ignored => {
                            pointer_input(&mut state, &surface, pointer)?;
                        }
                        ChromePointer::Handled => {}
                        #[cfg(windows)]
                        ChromePointer::BeginWindowDrag(handle) => {
                            // Drop `state` before posting; `begin_window_drag` runs a synchronous Win32
                            // modal move loop that pumps UI channel messages and surface resize events.
                            drop(state);
                            if let Err(error) = ui_context.post(move || begin_window_drag(handle)) {
                                tracing::warn!(%error, "Could not schedule native window drag");
                            }
                        }
                    }
                    Ok(true)
                }
                SurfaceInput::Key {
                    down,
                    key,
                    physical_key,
                    modifiers,
                    key_symbol,
                    ..
                } => {
                    // Alt+F4 closes this window rather than the remote page.
                    if *physical_key == Some(rustolonia::PhysicalKey::F4) && modifiers.alt() {
                        return Ok(false);
                    }
                    // F11 toggles browser fullscreen even while chrome is hidden.
                    let is_f11 =
                        *key == Some(rustolonia::Key::F11) || *physical_key == Some(rustolonia::PhysicalKey::F11);
                    if is_f11 && !modifiers.control() && !modifiers.alt() {
                        if *down {
                            with_chrome(|window| state.toggle_browser_fullscreen(&surface, window)).transpose()?;
                        }
                        return Ok(true);
                    }
                    // Escape closes an open modal panel or downloads popover, or leaves fullscreen, without sending it to the page.
                    let is_escape =
                        *key == Some(rustolonia::Key::Escape) || *physical_key == Some(rustolonia::PhysicalKey::Escape);
                    if *down && is_escape {
                        let handled = with_chrome(|window| -> rustolonia::Result<bool> {
                            if let Some(popup_id) = window.page_context_menu.dismiss()? {
                                if let Some(input) = &state.input {
                                    state.link.popup_cancel(input, popup_id);
                                }
                                return Ok(true);
                            }
                            if let Some(request_id) = window.external_handoff.dismiss()? {
                                if let Some(input) = &state.input {
                                    state.link.open_external_rsp(
                                        input,
                                        request_id,
                                        now_browser_pdu::NowBrowserDecision::Deny,
                                    );
                                }
                                return Ok(true);
                            }
                            if let Some(request_id) = window.cred_save_card.dismiss()? {
                                if let Some(input) = &state.input {
                                    state.link.cred_save_rsp(
                                        input,
                                        now_browser_pdu::NowBrowserCredSaveRspMsg::new(
                                            request_id,
                                            now_browser_pdu::NowBrowserDecision::Dismiss,
                                            false,
                                        ),
                                    );
                                }
                                return Ok(true);
                            }
                            if window.overlays.close_panel()? {
                                state.sync_new_tab(window)?;
                                return Ok(true);
                            }
                            if window.downloads_panel.is_open() {
                                window.downloads_panel.close()?;
                                return Ok(true);
                            }
                            if let Some((tab, _)) = window.fullscreen {
                                state.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::EXIT_FULLSCREEN)]);
                                return Ok(true);
                            }
                            if window.browser_fullscreen.is_some()
                                || matches!(
                                    window.window.as_ref().and_then(|f| f.window_state().ok()),
                                    Some(WindowState::FullScreen)
                                )
                            {
                                state.toggle_browser_fullscreen(&surface, window)?;
                                return Ok(true);
                            }
                            Ok(false)
                        })
                        .transpose()?
                        .unwrap_or(false);
                        if handled {
                            return Ok(true);
                        }
                    }
                    if *down {
                        let found = with_chrome(|window| find_key(&mut state, window, *key, *modifiers))
                            .transpose()?
                            .unwrap_or(false);
                        if found {
                            return Ok(true);
                        }
                    }
                    let handling = with_chrome(|window| {
                        chrome_key_input(
                            &mut state,
                            &surface,
                            window,
                            *down,
                            *key,
                            *physical_key,
                            key_symbol.as_deref(),
                            *modifiers,
                        )
                    })
                    .transpose()?
                    .unwrap_or(ChromeKeyInput::Page);
                    match handling {
                        ChromeKeyInput::Page => {}
                        // Win32 suppresses the text event if the key down was marked handled.
                        ChromeKeyInput::TextInput => return Ok(false),
                        ChromeKeyInput::Handled => return Ok(true),
                    }
                    let Some(scancode) = physical_key.and_then(keymap::scancode) else {
                        return Ok(false);
                    };
                    let operation = if *down {
                        Operation::KeyPressed(scancode)
                    } else {
                        Operation::KeyReleased(scancode)
                    };
                    let events = state.keyboard.apply([operation]);
                    state.send(events);
                    Ok(true)
                }
                // Physical keys with hardware scancodes are already handled above, so `SurfaceInput::Text` only fires
                // here for the focused address field, IME commits, or Unicode text injection without a scancode.
                SurfaceInput::Text(text) => {
                    let text_handled = with_chrome(|window| {
                        if window.chrome.takes_keys() {
                            window.chrome.text(text);
                            state.refresh_omnibox(window)?;
                            state.draw(&surface, window)?;
                            rustolonia::Result::Ok(true)
                        } else if window.granted.text_composition
                            && let Some(tab) = window.chrome.active_tab()
                            && let Some(input) = &state.input
                        {
                            let filtered: String = text.chars().filter(|ch| !ch.is_control()).collect();
                            if !filtered.is_empty() {
                                let doc_id = window.chrome.active_document_id();
                                state.link.text_commit(input, tab, doc_id, &filtered);
                            }
                            rustolonia::Result::Ok(true)
                        } else {
                            rustolonia::Result::Ok(false)
                        }
                    })
                    .transpose()?
                    .unwrap_or(false);
                    if !text_handled {
                        let operations = unicode_text_operations(text);
                        if !operations.is_empty() {
                            let events = state.keyboard.apply(operations);
                            state.send(events);
                        }
                    }
                    Ok(true)
                }
            }
        })?
    };
    surface.set_background(Some(0xFF20_2124))?;
    state.lock().expect("window state lock poisoned").surface = Some(surface.clone());

    let layers = Panel::new()?;
    layers.children()?.add(surface.control().clone())?;
    layers.children()?.add(overlays_root)?;
    layers.children()?.add(banner)?;
    layers.children()?.add(bubble_root)?;
    layers.children()?.add(indicator_badge_root)?;
    layers.children()?.add(corner_root)?;
    layers.children()?.add(hint_root)?;
    layers.children()?.add(card_root)?;
    layers.children()?.add(external_handoff_root)?;
    layers.children()?.add(cred_save_card_root)?;
    layers.children()?.add(notification_toast_root)?;
    layers.children()?.add(crashed_tab_root)?;
    layers.children()?.add(page_context_menu_root)?;

    let window = Window::new()?;
    // Window-wide fallback so F11, Esc, and global zoom/settings shortcuts work even when no child control has focus
    // (for example after a menu flyout closes).
    {
        let state = Arc::clone(&state);
        window.on_key_down(scope, move |args| {
            if args.handled {
                return;
            }
            let ctrl = args.key_modifiers.contains(rustolonia::KeyModifiers::CONTROL);
            let alt = args.key_modifiers.contains(rustolonia::KeyModifiers::ALT);
            let shift = args.key_modifiers.contains(rustolonia::KeyModifiers::SHIFT);
            let meta = args.key_modifiers.contains(rustolonia::KeyModifiers::META);
            let is_f11 = (args.key == rustolonia::Key::F11 || args.physical_key == rustolonia::PhysicalKey::F11)
                && !ctrl
                && !alt;
            let is_escape = (args.key == rustolonia::Key::Escape
                || args.physical_key == rustolonia::PhysicalKey::Escape)
                && args.key_modifiers == rustolonia::KeyModifiers::NONE;
            let global_shortcut = if ctrl && !alt && !meta {
                match chrome_key_from_input(Some(args.key), Some(args.physical_key), args.key_symbol.as_deref()) {
                    Some(key @ devolutions_browser_chrome::Key::Character('+' | '-' | '0' | ',')) => Some(key),
                    _ => None,
                }
            } else {
                None
            };
            if !is_f11 && !is_escape && global_shortcut.is_none() {
                return;
            }
            let mut state = state.lock().expect("window state lock poisoned");
            let Some(surface) = state.surface.clone() else {
                return;
            };
            let handled = with_chrome(|window| -> rustolonia::Result<bool> {
                if is_f11 {
                    state.toggle_browser_fullscreen(&surface, window)?;
                    return Ok(true);
                }
                if is_escape {
                    if let Some(popup_id) = window.page_context_menu.dismiss()? {
                        if let Some(input) = &state.input {
                            state.link.popup_cancel(input, popup_id);
                        }
                        return Ok(true);
                    }
                    if let Some(request_id) = window.external_handoff.dismiss()? {
                        if let Some(input) = &state.input {
                            state.link.open_external_rsp(
                                input,
                                request_id,
                                now_browser_pdu::NowBrowserDecision::Deny,
                            );
                        }
                        return Ok(true);
                    }
                    if let Some(request_id) = window.cred_save_card.dismiss()? {
                        if let Some(input) = &state.input {
                            state.link.cred_save_rsp(
                                input,
                                now_browser_pdu::NowBrowserCredSaveRspMsg::new(
                                    request_id,
                                    now_browser_pdu::NowBrowserDecision::Dismiss,
                                    false,
                                ),
                            );
                        }
                        return Ok(true);
                    }
                    if window.overlays.close_panel()? {
                        state.sync_new_tab(window)?;
                        return Ok(true);
                    }
                    if window.downloads_panel.is_open() {
                        window.downloads_panel.close()?;
                        return Ok(true);
                    }
                    if let Some((tab, _)) = window.fullscreen {
                        state.send_commands(vec![NowBrowserTabCommandMsg::new(tab, Command::EXIT_FULLSCREEN)]);
                        return Ok(true);
                    }
                    if window.browser_fullscreen.is_some()
                        || matches!(
                            window.window.as_ref().and_then(|f| f.window_state().ok()),
                            Some(WindowState::FullScreen)
                        )
                    {
                        state.toggle_browser_fullscreen(&surface, window)?;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                if let Some(key) = global_shortcut
                    && window.chrome.shown()
                {
                    let outcome = window
                        .chrome
                        .key(key, devolutions_browser_chrome::Modifiers { ctrl, shift, alt, meta });
                    if let KeyOutcome::Chrome { commands, actions } = outcome {
                        clear_pending_auto_zoom(&mut window.tab_zoom, &commands);
                        state.send_commands(commands);
                        state.handle_chrome_actions(&surface, window, actions)?;
                        state.draw(&surface, window)?;
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .and_then(Result::ok)
            .unwrap_or(false);
            if handled {
                args.handled = true;
            }
        })?;
    }
    #[cfg(windows)]
    {
        // Keep Avalonia's Window.Title empty so WindowDrawnDecorations does not draw
        // title text over the integrated tab strip; the real OS title is set via SetWindowTextW.
        window.set_title("")?;
        window.set_extend_client_area_to_decorations_hint(true)?;
        window.set_extend_client_area_title_bar_height_hint(TITLEBAR_HEIGHT_DIPS)?;
    }
    #[cfg(not(windows))]
    {
        window.set_title(title)?;
    }
    if let Some(icon) = icon {
        window.set_icon(icon.to_string_lossy())?;
    }
    window.set_width(initial_bounds.width)?;
    window.set_height(initial_bounds.height)?;
    if initial_bounds.maximized {
        window.set_window_state(WindowState::Maximized)?;
    }
    window.set_content(&layers)?;
    // Track live OS light/dark theme changes when ThemeMode::System is active.
    // Route through the channel so `set_requested_theme_variant` inside `apply_theme` never re-enters locks.
    {
        let messages = messages.clone();
        window.on_actual_theme_variant_changed(scope, move |()| {
            let _ = messages.send(Message::SystemThemeChanged);
        })?;
    }
    // Persist window size/maximized state and flush open tabs on close.
    {
        let window_ref = window.clone();
        window.on_closing(scope, move |_args| {
            with_chrome(|wc| {
                let ws = window_ref.window_state().unwrap_or(WindowState::Normal);
                let maximized = matches!(ws, WindowState::Maximized);
                let (width, height) = if matches!(ws, WindowState::Normal) {
                    (
                        window_ref.width().unwrap_or(wc.profile.window_bounds.width),
                        window_ref.height().unwrap_or(wc.profile.window_bounds.height),
                    )
                } else {
                    (wc.profile.window_bounds.width, wc.profile.window_bounds.height)
                };
                let bounds = WindowBounds {
                    width,
                    height,
                    maximized,
                };
                if let Err(error) = bounds.save(&WindowBounds::path(&wc.profile.layout.root)) {
                    tracing::warn!(%error, "Failed to save window bounds");
                }
                if !wc.profile.guest
                    && !wc.startup_plan.is_active()
                    && let Some(dir) = wc.profile.profile_dir.as_deref()
                    && let Err(error) = wc.session_store.save(&SessionStore::path(dir))
                {
                    tracing::warn!(%error, "Failed to flush session on close");
                }
            });
        })?;
    }
    scope.mount(window.clone())?;
    {
        let state = state.lock().expect("window state lock poisoned");
        with_chrome(|wc| {
            wc.window = Some(window.clone());
            if let Err(error) = state.apply_theme(&surface, wc) {
                tracing::warn!(%error, "Failed to apply initial theme");
            }
        });
    }
    // WebAuthn prompts are shown over the window; the session starts once the window is laid out, after this.
    let handle = scope.platform_handle(&window)?;
    state.lock().expect("window state lock poisoned").window_handle = handle;
    #[cfg(windows)]
    set_native_window_title(handle, title);
    surface.focus()?;
    Ok(())
}

enum ChromePointer {
    Ignored,
    Handled,
    #[cfg(windows)]
    BeginWindowDrag(isize),
}

/// Hands pointer input over the chrome, or that started there, to the chrome.
fn chrome_pointer(
    state: &mut State,
    surface: &PixelSurface,
    window: &mut WindowChrome,
    pointer: &PointerInput,
) -> rustolonia::Result<ChromePointer> {
    if !window.chrome.shown() {
        return Ok(ChromePointer::Ignored);
    }
    // Mouse X1 / X2 side buttons navigate Back / Forward anywhere over the window.
    if pointer.kind == PointerKind::Pressed && matches!(pointer.button, MouseButton::X1 | MouseButton::X2) {
        if let Some(tab) = window.chrome.active_tab() {
            let cmd = if pointer.button == MouseButton::X1 {
                Command::BACK
            } else {
                Command::FORWARD
            };
            state.send_commands(vec![NowBrowserTabCommandMsg::new(tab, cmd)]);
        }
        return Ok(ChromePointer::Handled);
    }
    let scaling = state.metrics.scaling.max(0.1);
    let (x, y) = (pointer.x * scaling, pointer.y * scaling);
    let over = y < f64::from(window.chrome.height()) && pointer.kind != PointerKind::Exited;
    if state.desktop_capture || !(over || window.chrome.has_capture()) {
        if state.over_chrome {
            state.over_chrome = false;
            window.chrome.pointer_leave();
            window.overlays.tooltip.hide()?;
            surface.set_cursor(if state.pointer.is_some() {
                Cursor::None
            } else {
                Cursor::Arrow
            })?;
        }
        if pointer.kind == PointerKind::Pressed {
            state.desktop_capture = true;
            // A click on the page takes the keyboard back from the address field and hides the omnibox.
            if window.chrome.takes_keys() {
                window.chrome.blur();
                window.omnibox_typed = None;
                window.overlays.omnibox.hide()?;
            }
        } else if pointer.kind == PointerKind::Released || pointer.kind == PointerKind::CaptureLost {
            state.desktop_capture = [MouseButton::Left, MouseButton::Right, MouseButton::Middle]
                .into_iter()
                .any(|button| pointer.is_pressed(button));
        }
        state.draw(surface, window)?;
        return Ok(ChromePointer::Ignored);
    }
    // Middle-click on a tab closes it immediately (closing the last tab closes the window).
    if pointer.kind == PointerKind::Pressed && pointer.button == MouseButton::Middle {
        window.overlays.tooltip.hide()?;
        if let Some(tab_id) = window.chrome.tab_at(x, y) {
            if window.chrome.tab_count() <= 1 {
                state.handle_chrome_actions(surface, window, vec![ChromeAction::CloseWindow])?;
            } else {
                let commands = vec![NowBrowserTabCommandMsg::new(tab_id, Command::CLOSE)];
                note_user_tab_activity(&mut window.startup_plan, &commands);
                state.send_commands(commands);
            }
        }
        return Ok(ChromePointer::Handled);
    }
    if pointer.kind == PointerKind::Pressed && pointer.button == MouseButton::Right {
        window.overlays.tooltip.hide()?;
        // Secondary press on back/forward lists history; on a tab opens its menu; on the address bar opens edit menu.
        if let Some((tab, button)) = window.chrome.history_button(x, y).filter(|_| window.granted.history) {
            state.request_history(window, tab, button);
        } else if let Some(menu) = window.chrome.tab_menu(x, y) {
            let entries: Vec<(String, i32)> = menu
                .entries()
                .iter()
                .zip(0..)
                .map(|(entry, index)| (entry.label(menu.muted, menu.pinned).to_owned(), index))
                .collect();
            window.tab_menu_target = Some(menu);
            window.tab_menu.open(surface.control(), &entries)?;
        } else if window.chrome.hit(x, y) == devolutions_browser_chrome::Hit::Address {
            if !window.chrome.takes_keys() {
                let _ = window.chrome.pointer_button(x, y, true);
                let _ = window.chrome.pointer_button(x, y, false);
            }
            let mut entries: Vec<(String, i32)> = Vec::new();
            if window.chrome.address_selected_text().is_some() {
                entries.push(("Cut".to_owned(), 0));
            }
            if !window.chrome.address_text().is_empty() {
                entries.push(("Copy".to_owned(), 1));
            }
            entries.push(("Paste".to_owned(), 2));
            entries.push(("Paste and go".to_owned(), 3));
            entries.push(("Select all".to_owned(), 4));
            window.address_menu.open(surface.control(), &entries)?;
            state.draw(surface, window)?;
        }
        return Ok(ChromePointer::Handled);
    }
    // Empty tab strip acts as the integrated window titlebar: double-click maximizes/restores, drag moves window.
    if pointer.kind == PointerKind::Pressed && pointer.button == MouseButton::Left {
        window.overlays.tooltip.hide()?;
        if window.chrome.on_empty_tab_strip(x, y) {
            let now = Instant::now();
            let double = window.last_strip_click.is_some_and(|(prev, px, py)| {
                now.duration_since(prev) <= Duration::from_millis(500)
                    && (x - px).abs() <= 8.0 * scaling
                    && (y - py).abs() <= 8.0 * scaling
            });
            if double {
                window.last_strip_click = None;
                if let Some(frame) = &window.window {
                    let next = match frame.window_state().unwrap_or(WindowState::Normal) {
                        WindowState::Maximized => WindowState::Normal,
                        _ => WindowState::Maximized,
                    };
                    state.set_window_state(next);
                }
                return Ok(ChromePointer::Handled);
            }
            window.last_strip_click = Some((now, x, y));
            #[cfg(windows)]
            let outcome = ChromePointer::BeginWindowDrag(state.window_handle);
            #[cfg(not(windows))]
            let outcome = ChromePointer::Handled;
            return Ok(outcome);
        }
        window.last_strip_click = None;
    }
    let typing = window.chrome.takes_keys();
    let result = match (pointer.kind, pointer.button) {
        (PointerKind::Pressed, MouseButton::Left) => window.chrome.pointer_button(x, y, true),
        (PointerKind::Released, MouseButton::Left) => window.chrome.pointer_button(x, y, false),
        (PointerKind::CaptureLost, _) if window.chrome.has_capture() => window.chrome.pointer_button(x, y, false),
        (PointerKind::Moved | PointerKind::Entered | PointerKind::Pressed | PointerKind::Released, _) => {
            window.chrome.pointer_move(x, y);
            PointerResult::default()
        }
        _ => PointerResult::default(),
    };
    if matches!(pointer.kind, PointerKind::Moved | PointerKind::Entered) && !window.chrome.has_capture() {
        let tip = window.chrome.hover_tip(x, y);
        window
            .overlays
            .tooltip
            .show(tip.as_deref(), pointer.x, pointer.y, state.metrics.width)?;
    } else if matches!(
        pointer.kind,
        PointerKind::Pressed | PointerKind::Exited | PointerKind::CaptureLost
    ) {
        window.overlays.tooltip.hide()?;
    }
    if !typing && window.chrome.takes_keys() {
        // Keys held for the page come up there before the address field takes the keyboard.
        let events = state.keyboard.release_all();
        state.send(events);
        state.refresh_omnibox(window)?;
    } else if typing && !window.chrome.takes_keys() {
        window.omnibox_typed = None;
        window.overlays.omnibox.hide()?;
    }
    let cursor = match window.chrome.hit(x, y) {
        devolutions_browser_chrome::Hit::Address => Cursor::Ibeam,
        devolutions_browser_chrome::Hit::Button => Cursor::Hand,
        devolutions_browser_chrome::Hit::Background => Cursor::Arrow,
    };
    surface.set_cursor(cursor)?;
    if !state.over_chrome {
        state.over_chrome = true;
        state.place_pointer(surface)?;
    }
    clear_pending_auto_zoom(&mut window.tab_zoom, &result.commands);
    note_user_tab_activity(&mut window.startup_plan, &result.commands);
    state.send_commands(result.commands);
    state.handle_chrome_actions(surface, window, result.actions)?;
    if let Some(summary) = window.chrome.take_site_info() {
        window.site_info.open_wrapped(surface.control(), &summary, 420.0)?;
        if window.granted.site_permissions
            && let Some(url) = window.chrome.active_url()
            && let Some(origin) = canonical_origin(url)
            && let Some(input) = &state.input
        {
            window.last_request = window.last_request.wrapping_add(1).max(1);
            let request_id = window.last_request;
            window.site_permissions_request = Some((request_id, summary));
            state.link.site_permissions_req(input, request_id, origin);
        }
    }
    state.draw(surface, window)?;
    Ok(ChromePointer::Handled)
}

/// Takes the keys of find in page: Ctrl+F opens the find bar, and F3 or Ctrl+G go to the next match, with Shift the
/// previous one. Returns whether it took the key, keeping it from the page.
fn find_key(
    state: &mut State,
    window: &mut WindowChrome,
    key: Option<rustolonia::Key>,
    modifiers: rustolonia::pixel_surface::Modifiers,
) -> rustolonia::Result<bool> {
    if !window.granted.find || modifiers.alt() {
        return Ok(false);
    }
    match key {
        Some(rustolonia::Key::F) if modifiers.control() => state.open_find(window)?,
        Some(rustolonia::Key::F3) if window.find.tab().is_some() => state.find_event(
            window,
            FindEvent::Next {
                forward: !modifiers.shift(),
            },
        )?,
        Some(rustolonia::Key::G) if modifiers.control() && window.find.tab().is_some() => state.find_event(
            window,
            FindEvent::Next {
                forward: !modifiers.shift(),
            },
        )?,
        _ => return Ok(false),
    }
    Ok(true)
}

enum ChromeKeyInput {
    Page,
    TextInput,
    Handled,
}

/// Routes the address field's editing keys and browser shortcuts separately from page input.
#[expect(
    clippy::too_many_arguments,
    reason = "forwards all fields of a SurfaceInput::Key event"
)]
fn chrome_key_input(
    state: &mut State,
    surface: &PixelSurface,
    window: &mut WindowChrome,
    down: bool,
    key: Option<rustolonia::Key>,
    physical_key: Option<rustolonia::PhysicalKey>,
    key_symbol: Option<&str>,
    modifiers: rustolonia::pixel_surface::Modifiers,
) -> rustolonia::Result<ChromeKeyInput> {
    if !window.chrome.shown() {
        return Ok(ChromeKeyInput::Page);
    }
    if !down {
        let held = physical_key.and_then(|physical| state.chrome_keys.iter().position(|&key| key == physical));
        if let Some(index) = held {
            state.chrome_keys.swap_remove(index);
            return Ok(ChromeKeyInput::Handled);
        }
        return Ok(if window.chrome.takes_keys() {
            ChromeKeyInput::Handled
        } else {
            ChromeKeyInput::Page
        });
    }
    let typing = window.chrome.takes_keys();
    let outcome = match chrome_key_from_input(key, physical_key, key_symbol) {
        Some(key) => window.chrome.key(
            key,
            devolutions_browser_chrome::Modifiers {
                ctrl: modifiers.control(),
                shift: modifiers.shift(),
                alt: modifiers.alt(),
                meta: modifiers.meta(),
            },
        ),
        // Other keys type text, which arrives on its own while the address field has focus.
        None if typing => KeyOutcome::TextInput,
        None => KeyOutcome::Page,
    };
    let awaits_text = matches!(outcome, KeyOutcome::TextInput);
    match outcome {
        KeyOutcome::Page => return Ok(ChromeKeyInput::Page),
        KeyOutcome::TextInput => {}
        KeyOutcome::Chrome { commands, actions } => {
            clear_pending_auto_zoom(&mut window.tab_zoom, &commands);
            note_user_tab_activity(&mut window.startup_plan, &commands);
            state.send_commands(commands);
            state.handle_chrome_actions(surface, window, actions)?;
        }
        KeyOutcome::Copy(text) => {
            window.copy_address_text(text);
        }
        KeyOutcome::Paste => {
            window.request_address_paste(state, false)?;
        }
    }
    if let Some(physical) = physical_key {
        state.chrome_keys.push(physical);
    }
    if awaits_text {
        return Ok(ChromeKeyInput::TextInput);
    }
    if !typing && window.chrome.takes_keys() {
        // Keys held for the page come up there before the address field takes the keyboard.
        let events = state.keyboard.release_all();
        state.send(events);
        state.refresh_omnibox(window)?;
    } else if typing && !window.chrome.takes_keys() {
        window.omnibox_typed = None;
        window.overlays.omnibox.hide()?;
    }
    state.draw(surface, window)?;
    Ok(ChromeKeyInput::Handled)
}

fn pointer_input(state: &mut State, surface: &PixelSurface, pointer: &PointerInput) -> rustolonia::Result<()> {
    state.mouse = (pointer.x, pointer.y);
    let position = state.desktop_position(pointer.x, pointer.y);
    let button = match pointer.button {
        MouseButton::Left => Some(RdpButton::Left),
        MouseButton::Right => Some(RdpButton::Right),
        MouseButton::Middle => Some(RdpButton::Middle),
        MouseButton::X1 => Some(RdpButton::X1),
        MouseButton::X2 => Some(RdpButton::X2),
        _ => None,
    };
    let mut operations = vec![Operation::MouseMove(position)];
    match pointer.kind {
        PointerKind::Pressed => operations.extend(button.map(Operation::MouseButtonPressed)),
        PointerKind::Released => operations.extend(button.map(Operation::MouseButtonReleased)),
        PointerKind::Wheel => {
            // One notch is 120 units ([MS-RDPBCGR] 2.2.8.1.1.3.1.1.3).
            #[expect(clippy::cast_possible_truncation, reason = "clamped to i16")]
            let units = |notches: f64| (notches * 120.0).round().clamp(-32768.0, 32767.0) as i16;
            if pointer.delta_y != 0.0 {
                operations.push(Operation::WheelRotations(WheelRotations {
                    is_vertical: true,
                    rotation_units: units(pointer.delta_y),
                }));
            }
            if pointer.delta_x != 0.0 {
                operations.push(Operation::WheelRotations(WheelRotations {
                    is_vertical: false,
                    rotation_units: units(pointer.delta_x),
                }));
            }
        }
        // A lost capture means the buttons came up somewhere the surface did not see.
        PointerKind::CaptureLost => {
            let events = state.keyboard.release_all();
            state.send(events);
        }
        _ => {}
    }
    let events = state.keyboard.apply(operations);
    state.send(events);
    state.place_pointer(surface)
}

/// Converts non-control characters from a text-input event into RDP Unicode key press/release operations.
fn unicode_text_operations(text: &str) -> Vec<Operation> {
    let mut operations = Vec::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if !ch.is_control() {
            operations.push(Operation::UnicodeKeyPressed(ch));
            operations.push(Operation::UnicodeKeyReleased(ch));
        }
    }
    operations
}

/// Returns whether a settled resize changes the remote desktop size or scale.
///
/// Sending a redundant `RdpInputEvent::Resize` when the server is already at that size produces no
/// `ResetGraphics` or `DeactivateAll` response, causing `ironrdp-client`'s 8-second display-control
/// timeout to fire and reconnect in a loop.
fn should_send_resize(
    current_desktop: (u32, u32),
    current_scale: u32,
    last_request: Option<(u16, u16, u32)>,
    next: (u16, u16, u32),
) -> bool {
    if last_request == Some(next) {
        return false;
    }
    if last_request.is_some() {
        return true;
    }
    let (width, height, scale) = next;
    current_desktop != (u32::from(width), u32::from(height)) || current_scale != scale
}

/// Returns whether `url` represents an empty or blank tab that does not carry real user content.
fn is_blank_url(url: &str) -> bool {
    url.is_empty() || url == devolutions_browser_chrome::BLANK_PAGE
}

/// Computes the startup/session-restore plan for a newly opened window or reconnection.
fn plan_startup(settings: &Settings, session: &SessionStore, mode: StartupMode) -> StartupPlan {
    let max_tabs = devolutions_browser_chrome::TAB_SLOTS;
    let saved_tabs = || -> (Vec<RestoredTab>, usize) {
        let mut tabs = Vec::new();
        let mut active_index = 0;
        for (idx, tab) in session.tabs.iter().enumerate() {
            if is_blank_url(&tab.url) {
                continue;
            }
            if idx == session.active_index {
                active_index = tabs.len();
            }
            tabs.push(RestoredTab {
                url: tab.url.clone(),
                pinned: tab.pinned,
                muted: tab.muted,
            });
            if tabs.len() >= max_tabs {
                break;
            }
        }
        let active_index = active_index.min(tabs.len().saturating_sub(1));
        (tabs, active_index)
    };
    match mode {
        StartupMode::Local => {
            if settings.startup != StartupBehavior::RestoreTabs {
                return StartupPlan::None;
            }
            let (tabs, active_index) = saved_tabs();
            let needs_restore = tabs.len() > 1 || tabs.first().is_some_and(|t| t.pinned || t.muted);
            if !needs_restore {
                StartupPlan::None
            } else {
                StartupPlan::LocalRestore { tabs, active_index }
            }
        }
        StartupMode::Remote => {
            let (mut tabs, active_index) = match settings.startup {
                StartupBehavior::RestoreTabs => saved_tabs(),
                StartupBehavior::Homepage => (vec![RestoredTab::plain(settings.effective_homepage().to_owned())], 0),
                StartupBehavior::NewTab => (Vec::new(), 0),
            };
            if tabs.is_empty()
                && let Some(url) = settings.effective_new_tab_url()
            {
                tabs.push(RestoredTab::plain(url.to_owned()));
            }
            if tabs.is_empty() {
                return StartupPlan::None;
            }
            StartupPlan::RemoteInitialTabs { tabs, active_index }
        }
    }
}

/// Concrete tab navigation/creation/metadata actions emitted by [`advance_startup`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum StartupAction {
    Navigate { tab_id: u32, url: String },
    NewTab(String),
    SetPinned { tab_id: u32, pinned: bool },
    SetMuted { tab_id: u32, muted: bool },
    Activate { tab_id: u32 },
}

/// Advances `plan` based on the server's currently reported tab snapshots in strip order.
fn advance_startup(plan: &mut StartupPlan, ordered_tabs: &[TabSnapshot], now: Instant) -> Vec<StartupAction> {
    if ordered_tabs.is_empty() {
        return Vec::new();
    }
    match plan {
        StartupPlan::None | StartupPlan::AwaitingUserActivity => Vec::new(),
        StartupPlan::LocalRestore { tabs, active_index } => {
            let restored = std::mem::take(tabs);
            let active = *active_index;
            let actions: Vec<StartupAction> = restored
                .iter()
                .skip(1)
                .map(|tab| StartupAction::NewTab(tab.url.clone()))
                .collect();
            *plan = StartupPlan::Settling {
                tabs: restored,
                active_index: active,
                until: now + STARTUP_SETTLE,
            };
            if actions.is_empty() {
                return advance_startup(plan, ordered_tabs, now);
            }
            actions
        }
        StartupPlan::RemoteInitialTabs { tabs, active_index } => {
            // Only populate an external server when it starts on a single blank tab; never overwrite live tabs.
            // If it already holds a non-blank page (e.g. container landing URL), keep `session.json` intact until
            // the user navigates or edits tabs.
            if ordered_tabs.len() == 1 && is_blank_url(&ordered_tabs[0].url) {
                let restored = std::mem::take(tabs);
                let active = *active_index;
                let mut actions = Vec::with_capacity(restored.len());
                if let Some(first) = restored.first() {
                    actions.push(StartupAction::Navigate {
                        tab_id: ordered_tabs[0].id,
                        url: first.url.clone(),
                    });
                }
                actions.extend(
                    restored
                        .iter()
                        .skip(1)
                        .map(|tab| StartupAction::NewTab(tab.url.clone())),
                );
                *plan = StartupPlan::Settling {
                    tabs: restored,
                    active_index: active,
                    until: now + STARTUP_SETTLE,
                };
                actions
            } else {
                *plan = StartupPlan::AwaitingUserActivity;
                Vec::new()
            }
        }
        StartupPlan::Settling {
            tabs,
            active_index,
            until,
        } => {
            let non_blank: Vec<&TabSnapshot> = ordered_tabs.iter().filter(|tab| !is_blank_url(&tab.url)).collect();
            if non_blank.len() >= tabs.len() {
                let mut actions = Vec::new();
                for (expected, actual) in tabs.iter().zip(non_blank.iter()) {
                    if expected.pinned && !actual.pinned {
                        actions.push(StartupAction::SetPinned {
                            tab_id: actual.id,
                            pinned: true,
                        });
                    }
                    if expected.muted && !actual.muted {
                        actions.push(StartupAction::SetMuted {
                            tab_id: actual.id,
                            muted: true,
                        });
                    }
                }
                if let Some(target) = non_blank.get(*active_index)
                    && !target.active
                {
                    actions.push(StartupAction::Activate { tab_id: target.id });
                }
                *plan = StartupPlan::None;
                return actions;
            }
            if now >= *until {
                // Slow/incomplete restore: hold off overwriting `session.json` with a truncated tab list until the
                // user actively changes tabs or navigates.
                *plan = StartupPlan::AwaitingUserActivity;
            }
            Vec::new()
        }
    }
}

/// Resumes normal `session.json` persistence once the user initiates a tab or navigation command.
fn note_user_tab_activity(plan: &mut StartupPlan, commands: &[NowBrowserTabCommandMsg]) {
    if !matches!(plan, StartupPlan::AwaitingUserActivity | StartupPlan::Settling { .. }) {
        return;
    }
    let user_tab_change = commands.iter().any(|cmd| {
        matches!(
            cmd.command,
            Command::NAVIGATE
                | Command::NEW_TAB
                | Command::CLOSE
                | Command::BACK
                | Command::FORWARD
                | Command::DUPLICATE
                | Command::MOVE
                | Command::SET_PINNED
                | Command::SET_MUTED
                | Command::ACTIVATE
                | Command::GO_TO_HISTORY_ENTRY
        )
    });
    if user_tab_change {
        *plan = StartupPlan::None;
    }
}

/// Reconciles a tab's current URL and reported zoom level against saved per-origin preferences.
fn reconcile_tab_zoom(
    tab_zoom: &mut BTreeMap<u32, TabZoomState>,
    site_prefs: &mut SitePrefsStore,
    tab_id: u32,
    url: &str,
    reported_zoom: u16,
    zoom_changed: bool,
    now: Instant,
) -> ZoomAction {
    let Some(origin) = canonical_origin(url) else {
        tab_zoom.remove(&tab_id);
        return ZoomAction::None;
    };
    let same_origin = tab_zoom.get(&tab_id).is_some_and(|state| state.origin == origin);
    if !same_origin {
        let desired = site_prefs.zoom_for_url(url).unwrap_or(100);
        if reported_zoom != desired {
            tab_zoom.insert(
                tab_id,
                TabZoomState {
                    origin,
                    pending_auto: Some((desired, reported_zoom, now + AUTO_ZOOM_SETTLE)),
                    last_zoom: desired,
                },
            );
            return ZoomAction::Apply(desired);
        }
        tab_zoom.insert(
            tab_id,
            TabZoomState {
                origin,
                pending_auto: None,
                last_zoom: reported_zoom,
            },
        );
        return ZoomAction::None;
    }
    if !zoom_changed {
        return ZoomAction::None;
    }
    let Some(entry) = tab_zoom.get_mut(&tab_id) else {
        return ZoomAction::None;
    };
    if let Some((target, prev_zoom, until)) = entry.pending_auto {
        if reported_zoom == target {
            entry.pending_auto = None;
            entry.last_zoom = target;
            return ZoomAction::None;
        }
        if now < until && reported_zoom == prev_zoom {
            return ZoomAction::None;
        }
        entry.pending_auto = None;
    }
    if reported_zoom != entry.last_zoom {
        entry.last_zoom = reported_zoom;
        if site_prefs.set_zoom_for_url(url, reported_zoom) {
            return ZoomAction::Persist;
        }
    }
    ZoomAction::None
}

/// Clears any pending automatic-zoom suppression when the user explicitly issues `SET_ZOOM`.
fn clear_pending_auto_zoom(tab_zoom: &mut BTreeMap<u32, TabZoomState>, commands: &[NowBrowserTabCommandMsg]) {
    for cmd in commands {
        if cmd.command == Command::SET_ZOOM
            && let Some(entry) = tab_zoom.get_mut(&cmd.tab_id)
        {
            entry.pending_auto = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::SavedTab;

    // oracle: [MS-RDPEDISP] 2.2.2.2.1 takes even widths up to 8192 on each side; the browser server draws nothing
    // smaller than 320 x 240 (model::MIN_WIDTH / MIN_HEIGHT), and a surface below that has not been laid out yet
    // mutant: an odd width passed through, a size below the server's minimum requested, or a pre-layout size started
    #[test]
    fn desktop_sizes_fit_server_and_display_control() {
        assert_eq!(desktop_size((1281, 801)), (1280, 801));
        assert_eq!(desktop_size((10, 10)), (320, 240));
        assert_eq!(desktop_size((10_000, 9_000)), (8192, 8192));
        assert!(!laid_out((0, 0)));
        assert!(!laid_out((319, 800)));
        assert!(laid_out((320, 240)));
    }

    #[test]
    fn redundant_desktop_resizes_are_skipped() {
        // Already requested at connect or via previous resize: must not resend.
        assert!(!should_send_resize(
            (1920, 952),
            100,
            Some((1920, 952, 100)),
            (1920, 952, 100)
        ));
        assert!(!should_send_resize(
            (0, 0),
            100,
            Some((1600, 900, 100)),
            (1600, 900, 100)
        ));
        // Real size or scale changes must be sent.
        assert!(should_send_resize(
            (1600, 900),
            100,
            Some((1600, 900, 100)),
            (1920, 952, 100)
        ));
        assert!(should_send_resize(
            (1920, 952),
            100,
            Some((1920, 952, 100)),
            (1920, 952, 150)
        ));
        // Dragging back to the previous size while an intermediate resize is in flight must still send.
        assert!(should_send_resize(
            (1600, 900),
            100,
            Some((1280, 720, 100)),
            (1600, 900, 100)
        ));
        // With no prior request recorded, compare against observed desktop size and scale.
        assert!(!should_send_resize((1920, 952), 100, None, (1920, 952, 100)));
        assert!(should_send_resize((1920, 952), 100, None, (1920, 1000, 100)));
    }

    fn snap(id: u32, url: &str, title: &str, active: bool) -> TabSnapshot {
        TabSnapshot {
            id,
            url: url.to_owned(),
            title: title.to_owned(),
            active,
            pinned: false,
            muted: false,
        }
    }

    #[test]
    fn remote_startup_restores_tabs_flags_and_active_index_and_protects_session() {
        let settings = Settings {
            startup: StartupBehavior::RestoreTabs,
            ..Settings::default()
        };
        let session = SessionStore {
            tabs: vec![
                SavedTab {
                    url: "https://one.example.com/".to_owned(),
                    title: "One".to_owned(),
                    pinned: true,
                    muted: false,
                },
                SavedTab {
                    url: "https://two.example.com/".to_owned(),
                    title: "Two".to_owned(),
                    pinned: false,
                    muted: true,
                },
            ],
            active_index: 0,
            closed_tabs: Vec::new(),
        };
        let t0 = Instant::now();
        let mut plan = plan_startup(&settings, &session, StartupMode::Remote);
        assert!(plan.is_active());

        let blank_tabs = vec![snap(1, "about:blank", "", true)];
        let actions = advance_startup(&mut plan, &blank_tabs, t0);
        assert_eq!(
            actions,
            vec![
                StartupAction::Navigate {
                    tab_id: 1,
                    url: "https://one.example.com/".to_owned(),
                },
                StartupAction::NewTab("https://two.example.com/".to_owned()),
            ]
        );
        // Still settling while only 1 of 2 tabs has reported a non-blank URL.
        assert!(plan.is_active());
        let partial = vec![snap(1, "https://one.example.com/", "One", true)];
        assert!(advance_startup(&mut plan, &partial, t0 + Duration::from_millis(200)).is_empty());
        assert!(plan.is_active());

        // Once both tabs arrive (server activates the newest tab 2), settling restores pinned/muted and activates tab 1.
        let both = vec![
            snap(1, "https://one.example.com/", "One", false),
            snap(2, "https://two.example.com/", "Two", true),
        ];
        assert_eq!(
            advance_startup(&mut plan, &both, t0 + Duration::from_millis(400)),
            vec![
                StartupAction::SetPinned {
                    tab_id: 1,
                    pinned: true,
                },
                StartupAction::SetMuted { tab_id: 2, muted: true },
                StartupAction::Activate { tab_id: 1 },
            ]
        );
        assert!(!plan.is_active());
    }

    #[test]
    fn remote_startup_does_not_overwrite_populated_server_or_clobber_saved_session() {
        let settings = Settings {
            startup: StartupBehavior::Homepage,
            homepage: "https://home.example.com/".to_owned(),
            ..Settings::default()
        };
        let mut plan = plan_startup(&settings, &SessionStore::default(), StartupMode::Remote);
        let live_tabs = vec![snap(1, "https://already-open.example.com/", "Live", true)];
        let actions = advance_startup(&mut plan, &live_tabs, Instant::now());
        assert!(actions.is_empty());
        // Remains active in `AwaitingUserActivity` so `session.json` is not overwritten until user interacts.
        assert_eq!(plan, StartupPlan::AwaitingUserActivity);
        note_user_tab_activity(
            &mut plan,
            &[NowBrowserTabCommandMsg::new(1, Command::NAVIGATE).with_text("https://user.example/")],
        );
        assert!(!plan.is_active());
    }

    #[test]
    fn local_startup_timeout_moves_to_awaiting_user_activity_instead_of_truncating_session() {
        let settings = Settings {
            startup: StartupBehavior::RestoreTabs,
            ..Settings::default()
        };
        let session = SessionStore {
            tabs: vec![
                SavedTab {
                    url: "https://first.example.com/".to_owned(),
                    title: "First".to_owned(),
                    pinned: false,
                    muted: false,
                },
                SavedTab {
                    url: "https://second.example.com/".to_owned(),
                    title: "Second".to_owned(),
                    pinned: false,
                    muted: false,
                },
            ],
            active_index: 0,
            closed_tabs: Vec::new(),
        };
        let t0 = Instant::now();
        let mut plan = plan_startup(&settings, &session, StartupMode::Local);
        let first_only = vec![snap(1, "https://first.example.com/", "First", true)];
        let actions = advance_startup(&mut plan, &first_only, t0);
        assert_eq!(
            actions,
            vec![StartupAction::NewTab("https://second.example.com/".to_owned())]
        );
        assert!(plan.is_active());
        // If the second tab never opens before timeout, stay protected until user interaction.
        assert!(advance_startup(&mut plan, &first_only, t0 + STARTUP_SETTLE).is_empty());
        assert_eq!(plan, StartupPlan::AwaitingUserActivity);
    }

    #[test]
    fn per_origin_zoom_resets_and_applies_across_origin_changes_without_bleed() {
        let mut prefs = SitePrefsStore::default();
        assert!(prefs.set_zoom_for_url("https://app.example.com/a", 125));
        assert!(prefs.set_zoom_for_url("https://wide.example.com/", 175));
        let mut tab_zoom = BTreeMap::new();
        let t0 = Instant::now();

        // Entering `app.example.com` at 100% triggers Apply(125).
        assert_eq!(
            reconcile_tab_zoom(
                &mut tab_zoom,
                &mut prefs,
                1,
                "https://app.example.com/b",
                100,
                false,
                t0
            ),
            ZoomAction::Apply(125)
        );
        // Stale 100% echo while SET_ZOOM is in flight is ignored and does not erase 125%.
        assert_eq!(
            reconcile_tab_zoom(
                &mut tab_zoom,
                &mut prefs,
                1,
                "https://app.example.com/b",
                100,
                true,
                t0 + Duration::from_millis(100)
            ),
            ZoomAction::None
        );
        assert_eq!(prefs.zoom_for_url("https://app.example.com/b"), Some(125));

        // Server confirms 125%: clears pending_auto without re-saving.
        assert_eq!(
            reconcile_tab_zoom(
                &mut tab_zoom,
                &mut prefs,
                1,
                "https://app.example.com/b",
                125,
                true,
                t0 + Duration::from_millis(200)
            ),
            ZoomAction::None
        );

        // User zooms to 150%: persisted.
        assert_eq!(
            reconcile_tab_zoom(
                &mut tab_zoom,
                &mut prefs,
                1,
                "https://app.example.com/b",
                150,
                true,
                t0 + Duration::from_millis(300)
            ),
            ZoomAction::Persist
        );
        assert_eq!(prefs.zoom_for_url("https://app.example.com/b"), Some(150));

        // Navigating to `other.example.com` (no saved zoom) while tab is still at 150% resets zoom to 100%.
        assert_eq!(
            reconcile_tab_zoom(
                &mut tab_zoom,
                &mut prefs,
                1,
                "https://other.example.com/",
                150,
                false,
                t0 + Duration::from_millis(400)
            ),
            ZoomAction::Apply(100)
        );
        // Stale 150% echo while reset to 100% is in flight does not save 150% onto `other.example.com`.
        assert_eq!(
            reconcile_tab_zoom(
                &mut tab_zoom,
                &mut prefs,
                1,
                "https://other.example.com/",
                150,
                true,
                t0 + Duration::from_millis(500)
            ),
            ZoomAction::None
        );
        assert_eq!(prefs.zoom_for_url("https://other.example.com/"), None);

        // Navigating from 150% directly to `wide.example.com` (saved 175%) still applies 175%.
        assert_eq!(
            reconcile_tab_zoom(
                &mut tab_zoom,
                &mut prefs,
                1,
                "https://wide.example.com/dash",
                150,
                false,
                t0 + Duration::from_millis(600)
            ),
            ZoomAction::Apply(175)
        );
        assert_eq!(prefs.zoom_for_url("https://app.example.com/"), Some(150));
    }

    #[test]
    fn unicode_text_operations_skips_control_chars_and_pairs_press_release() {
        let ops: Vec<(bool, char)> = unicode_text_operations("A\r\né\x00")
            .into_iter()
            .map(|op| match op {
                Operation::UnicodeKeyPressed(ch) => (true, ch),
                Operation::UnicodeKeyReleased(ch) => (false, ch),
                other => panic!("unexpected operation: {other:?}"),
            })
            .collect();
        assert_eq!(ops, vec![(true, 'A'), (false, 'A'), (true, 'é'), (false, 'é')]);
        assert!(unicode_text_operations("\n\t\x1b").is_empty());
    }
}
