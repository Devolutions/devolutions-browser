//! Browser engine abstraction supporting both the Chromium (CEF) and Sanderling (Servo) backends behind a single
//! server interface.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;

use crate::cursor::CursorShape;

#[cfg(feature = "chromium")]
pub(crate) mod chromium;
#[cfg(feature = "sanderling")]
pub(crate) mod sanderling;
#[cfg(feature = "untitled")]
pub(crate) mod untitled;
#[cfg(feature = "untitled")]
mod untitled_webauthn;

#[cfg(not(any(feature = "chromium", feature = "sanderling", feature = "untitled")))]
compile_error!("Enable at least one browser engine feature (`chromium` / `runtime`, `sanderling`, or `untitled`).");

/// Selected browser engine backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    #[cfg(feature = "chromium")]
    Chromium,
    #[cfg(feature = "sanderling")]
    Sanderling,
    #[cfg(feature = "untitled")]
    Untitled,
}

/// Process launch parameters forwarded from platform entry points to [`Engine::new`].
pub struct LaunchContext<'a> {
    #[cfg(feature = "chromium")]
    pub(crate) cef_main_args: Option<&'a cef::MainArgs>,
    #[cfg(feature = "chromium")]
    pub(crate) cef_sandbox_info: *mut u8,
    pub(crate) backend: BackendKind,
    _marker: std::marker::PhantomData<&'a ()>,
}

impl<'a> LaunchContext<'a> {
    #[cfg(feature = "chromium")]
    pub(crate) fn chromium(main_args: &'a cef::MainArgs, sandbox_info: *mut u8) -> Self {
        Self {
            cef_main_args: Some(main_args),
            cef_sandbox_info: sandbox_info,
            backend: BackendKind::Chromium,
            _marker: std::marker::PhantomData,
        }
    }

    #[cfg(feature = "sanderling")]
    pub(crate) fn sanderling() -> Self {
        Self {
            #[cfg(feature = "chromium")]
            cef_main_args: None,
            #[cfg(feature = "chromium")]
            cef_sandbox_info: std::ptr::null_mut(),
            backend: BackendKind::Sanderling,
            _marker: std::marker::PhantomData,
        }
    }

    #[cfg(feature = "untitled")]
    pub(crate) fn untitled() -> Self {
        Self {
            #[cfg(feature = "chromium")]
            cef_main_args: None,
            #[cfg(feature = "chromium")]
            cef_sandbox_info: std::ptr::null_mut(),
            backend: BackendKind::Untitled,
            _marker: std::marker::PhantomData,
        }
    }
}

/// Rectangle in view coordinates for popup placement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PopupRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// The websites allowed to use the redirected devices.
#[derive(Clone, Debug, Default)]
pub struct Permissions {
    /// May use the redirected camera and microphone.
    pub media: crate::origin::OriginPolicy,
    /// May read the redirected client location.
    pub location: crate::origin::OriginPolicy,
    /// Ask the user interactively when a non-allowlisted origin requests camera or microphone access.
    pub prompt_media: bool,
    /// Ask the user interactively when a non-allowlisted origin requests client location access.
    pub prompt_location: bool,
}

/// Where the browser sends its traffic, in Chromium's `--proxy-server` and `--proxy-bypass-list` forms.
#[derive(Clone, Debug)]
pub struct Proxy {
    pub server: String,
    pub bypass_list: Option<String>,
}

/// Downloads saved on the client's drives through the file panel, while the client offers no download drive.
#[allow(dead_code)]
#[derive(Clone)]
pub struct SaveDownloads {
    pub saves: Rc<RefCell<crate::save::Saves>>,
    /// Whether downloads go there, which the app decides each turn.
    pub enabled: Rc<Cell<bool>>,
    /// The downloads that went there, which stop once their save is gone.
    pub(crate) ids: Rc<RefCell<BTreeSet<u32>>>,
    /// The largest download the browser takes.
    pub(crate) limit: u64,
}

impl SaveDownloads {
    pub fn new(saves: Rc<RefCell<crate::save::Saves>>, limit: u64) -> Self {
        Self {
            saves,
            enabled: Rc::new(Cell::new(false)),
            ids: Rc::new(RefCell::new(BTreeSet::new())),
            limit,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug)]
pub enum Event {
    Paint {
        tab: i32,
        popup: bool,
        generation: u64,
        width: u16,
        height: u16,
        /// The areas the engine repainted, each in the view's coordinates.
        rects: Vec<crate::damage::Rect>,
        /// Each rectangle's BGRA rows in turn, tightly packed.
        pixels: Vec<u8>,
    },
    Popup {
        tab: i32,
        rect: PopupRect,
    },
    HidePopup(i32),
    Cursor(i32, CursorShape),
    Url(i32, String),
    Title(i32, String),
    /// A tab started or stopped loading, and whether it can go back and forward.
    Loading(i32, bool, bool, bool),
    Error(i32, String),
    Open(String),
    Closed(i32),
    /// A page opened a file chooser, which [`Engine::finish_file_chooser`] answers.
    FileChooser(crate::files::Request),
    /// [`Engine::print_for_printer`] wrote the PDF of a print job for the client printer `device`, or of a PDF to save
    /// on the client's drives when `None`, or failed to.
    PrinterPdf {
        device: Option<u32>,
        title: String,
        path: std::path::PathBuf,
        ok: bool,
    },
    /// A page asked a question, which [`Engine::finish_prompt`] answers.
    Prompt(crate::prompt::Request),
    /// Question `id` is no longer asked, as its page navigated away or took it back.
    PromptGone(u64),
    /// A tab's status text changed, such as the target of a hovered link; empty when it has none.
    StatusText(i32, String),
    /// How far a tab's page loaded, in thousandths.
    LoadProgress(i32, u16),
    /// A tab's page entered or left fullscreen.
    Fullscreen(i32, bool),
    /// How find in page goes in a tab.
    Found(i32, Found),
    /// A page asked to open a context menu, which [`Engine::finish_context_menu`] answers.
    ContextMenu(crate::chrome::ContextMenuRequest),
    /// The engine dismissed the open context menu for a tab.
    ContextMenuDismissed(i32),
    /// Copy text to the client clipboard from a context menu action.
    CopyText(String),
    /// Open the print dialog/offer for a tab from a context menu action.
    PrintTab(i32),
    /// A tab's renderer process terminated.
    Crashed(i32),
    /// A tab started loading a new top-level document (same-URL reload or cross-document navigation).
    DocumentCommit(i32),
    /// A tab's hovered tooltip text changed; empty hides it.
    Tooltip(i32, String),
    /// A tab's favicon was downloaded and re-encoded as PNG.
    Favicon {
        tab: i32,
        width: u16,
        height: u16,
        png: Vec<u8>,
    },
    /// A page attempted to navigate to an external protocol scheme (such as `mailto:` or `tel:`).
    ExternalProtocol {
        tab: i32,
        url: String,
    },
    /// The user chose "Open link in local browser" from the page context menu.
    OpenInClientBrowser {
        tab: i32,
        url: String,
    },
    /// A tab began using a sensitive resource (camera, microphone, or location).
    ResourceUsed {
        tab: i32,
        origin: String,
        resource: now_browser_pdu::NowBrowserIndicators,
    },
    /// A tab's IME composition / caret bounding rectangle changed in view coordinates.
    CaretRect(i32, now_browser_pdu::NowBrowserRect),
    /// A JSON event emitted by the tab's injected NOW-BROWSER page bridge (`__nowBrowserBridge` or isolated
    /// `__nowBrowserCredBridge`).
    PageBridge {
        tab: i32,
        from_isolated_world: bool,
        payload: String,
    },
}

/// How find in page goes: the matches so far, which one is selected, and where it is in the view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    pub matches: u32,
    /// The selected match, counting from 1, or 0 when none is.
    pub active: u32,
    pub rect: now_browser_pdu::NowBrowserRect,
    /// The search is over, so the count is final.
    pub last: bool,
}

/// An entry of a tab's history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub title: String,
    pub url: String,
}

/// What a tab shows beside its page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TabInfo {
    /// The zoom the user chose, in percent.
    pub zoom_percent: u32,
    /// It plays sound.
    pub audible: bool,
    /// The user muted it.
    pub muted: bool,
    /// The connection its page loaded over, once the engine reports one.
    pub ssl: Option<SslInfo>,
}

/// A page's connection, as the engine reports it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SslInfo {
    pub secure: bool,
    /// The certificate has errors.
    pub cert_errors: bool,
    /// The page loaded or ran content over HTTP.
    pub mixed_content: bool,
    /// Whom the certificate names, and who issued it.
    pub subject: String,
    pub issuer: String,
}

/// An edit command for a page, as its context menu offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    PastePlain,
    SelectAll,
    Delete,
}

/// Mouse button forwarded to the active browser engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButtonKind {
    Left,
    Middle,
    Right,
}

/// Modifier and pointer button state held alongside input events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
    pub alt_graph: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
    pub left_button: bool,
    pub middle_button: bool,
    pub right_button: bool,
}

/// Phase of a touch or pen contact event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    Pressed,
    Moved,
    Released,
    Cancelled,
}

/// Pointer kind for a touch or pen contact event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerKind {
    Touch,
    Pen,
    Eraser,
}

/// Backend-agnostic touch or pen contact event in view coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchInput {
    pub id: i32,
    pub x: f32,
    pub y: f32,
    pub radius_x: f32,
    pub radius_y: f32,
    pub rotation_angle: f32,
    pub pressure: f32,
    pub phase: TouchPhase,
    pub pointer: PointerKind,
    pub modifiers: InputModifiers,
}

/// Backend-agnostic keyboard event constructed from the RDP client's keyboard layout.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct KeyInput {
    pub scancode: ironrdp_keyboard_layout::Scancode,
    pub down: ironrdp_keyboard_layout::KeyDown,
    pub altgr: bool,
    pub modifiers: InputModifiers,
    pub system_key: bool,
    pub typing: bool,
}

/// Zoom level `level`, in steps of 20%, in percent.
pub fn zoom_percent(level: f64) -> u32 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "levels are clamped to -5..=5"
    )]
    let percent = (100.0 * 1.2_f64.powf(level.clamp(-5.0, 5.0))).round() as u32;
    percent
}

/// The zoom level for `percent`, 0 meaning 100%.
pub fn zoom_level(percent: u32) -> f64 {
    if percent == 0 {
        return 0.0;
    }
    (f64::from(percent) / 100.0).log(1.2).clamp(-5.0, 5.0)
}

pub fn allowed_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://") || url == "about:blank"
}

/// Whether `url` uses a non-web external protocol scheme (such as `mailto:` or `tel:`) that may be handed off to the
/// client over `NOW_BROWSER_OPEN_EXTERNAL_REQ_MSG` rather than rejected outright.
pub fn is_external_protocol_url(url: &str) -> bool {
    let Some((scheme, _)) = url.split_once(':') else {
        return false;
    };
    let lower = scheme.to_ascii_lowercase();
    let valid_syntax = lower.starts_with(|c: char| c.is_ascii_alphabetic())
        && lower
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    valid_syntax
        && !matches!(
            lower.as_str(),
            "http"
                | "https"
                | "javascript"
                | "data"
                | "blob"
                | "filesystem"
                | "file"
                | "vbscript"
                | "ms-msdt"
                | "search-ms"
                | "ms-appinstaller"
                | "about"
                | "chrome"
                | "devtools"
                | "view-source"
                | "ws"
                | "wss"
        )
}

#[cfg_attr(not(feature = "chromium"), expect(dead_code, reason = "used by Chromium request handler"))]
pub fn allowed_subframe_url(url: &str) -> bool {
    allowed_url(url)
        || url == "about:srcdoc"
        || url.starts_with("data:")
        || url.starts_with("blob:http://")
        || url.starts_with("blob:https://")
        || url.starts_with("blob:null/")
}

/// The origin of `url`, its scheme, host and port.
pub(crate) fn origin_of(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
            format!("{scheme}://{host}")
        }
        None => url.to_owned(),
    }
}

/// Canonical `http://` or `https://` origin of `url` (lowercased, without userinfo), or `None` for non-HTTP(S) URLs.
pub(crate) fn http_origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = if scheme.eq_ignore_ascii_case("https") {
        "https"
    } else if scheme.eq_ignore_ascii_case("http") {
        "http"
    } else {
        return None;
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    if host_port.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{}", host_port.to_ascii_lowercase()))
}

pub enum Engine {
    #[cfg(feature = "chromium")]
    Chromium(Box<chromium::Engine>),
    #[cfg(feature = "sanderling")]
    Sanderling(Box<sanderling::Engine>),
    #[cfg(feature = "untitled")]
    Untitled(Box<untitled::Engine>),
}

macro_rules! dispatch {
    ($self:expr, $method:ident ( $($arg:expr),* $(,)? )) => {
        match $self {
            #[cfg(feature = "chromium")]
            Self::Chromium(inner) => inner.$method($($arg),*),
            #[cfg(feature = "sanderling")]
            Self::Sanderling(inner) => inner.$method($($arg),*),
            #[cfg(feature = "untitled")]
            Self::Untitled(inner) => inner.$method($($arg),*),
        }
    };
}

impl Engine {
    #[expect(clippy::too_many_arguments, reason = "forwards Engine::new startup parameters")]
    pub fn new(
        launch: &LaunchContext<'_>,
        profile: &std::path::Path,
        persistent: bool,
        log_file: &std::path::Path,
        downloads: crate::download::runtime::Downloads,
        dvc_downloads: crate::dvc_transfer::DvcPushDownloadManager,
        save_downloads: SaveDownloads,
        permissions: Permissions,
        sound: crate::sound::AudioOutput,
        proxy: Option<Proxy>,
        pump: std::sync::Arc<crate::pump::Pump>,
    ) -> anyhow::Result<Self> {
        match launch.backend {
            #[cfg(feature = "chromium")]
            BackendKind::Chromium => Ok(Self::Chromium(Box::new(chromium::Engine::new(
                launch,
                profile,
                persistent,
                log_file,
                downloads,
                dvc_downloads,
                save_downloads,
                permissions,
                sound,
                proxy,
                pump,
            )?))),
            #[cfg(feature = "sanderling")]
            BackendKind::Sanderling => Ok(Self::Sanderling(Box::new(sanderling::Engine::new(
                launch,
                profile,
                persistent,
                log_file,
                downloads,
                dvc_downloads,
                save_downloads,
                permissions,
                sound,
                proxy,
                pump,
            )?))),
            #[cfg(feature = "untitled")]
            BackendKind::Untitled => Ok(Self::Untitled(Box::new(untitled::Engine::new(
                launch,
                profile,
                persistent,
                log_file,
                downloads,
                dvc_downloads,
                save_downloads,
                permissions,
                sound,
                proxy,
                pump,
            )?))),
        }
    }

    pub fn create(&mut self, tab: i32, url: &str, width: u16, height: u16, generation: u64) -> anyhow::Result<()> {
        dispatch!(self, create(tab, url, width, height, generation))
    }
    pub fn activate(&self, active: i32) {
        dispatch!(self, activate(active))
    }
    pub fn resize(&self, width: u16, height: u16, generation: u64) {
        dispatch!(self, resize(width, height, generation))
    }
    pub fn close(&self, tab: i32) -> anyhow::Result<()> {
        dispatch!(self, close(tab))
    }
    pub fn load_url(&self, tab: i32, url: &str) {
        dispatch!(self, load_url(tab, url))
    }
    pub fn go_back(&self, tab: i32) {
        dispatch!(self, go_back(tab))
    }
    pub fn go_forward(&self, tab: i32) {
        dispatch!(self, go_forward(tab))
    }
    pub fn reload(&self, tab: i32) {
        dispatch!(self, reload(tab))
    }
    pub fn reload_ignore_cache(&self, tab: i32) {
        dispatch!(self, reload_ignore_cache(tab))
    }
    pub fn stop_load(&self, tab: i32) {
        dispatch!(self, stop_load(tab))
    }
    pub fn set_focus(&self, tab: i32, focused: bool) {
        dispatch!(self, set_focus(tab, focused))
    }
    pub fn send_mouse_move(&self, tab: i32, x: i32, y: i32, leave: bool, modifiers: InputModifiers) {
        dispatch!(self, send_mouse_move(tab, x, y, leave, modifiers))
    }
    pub fn send_mouse_click(
        &self,
        tab: i32,
        x: i32,
        y: i32,
        button: MouseButtonKind,
        pressed: bool,
        modifiers: InputModifiers,
    ) {
        dispatch!(self, send_mouse_click(tab, x, y, button, pressed, modifiers))
    }
    pub fn send_mouse_wheel(&self, tab: i32, x: i32, y: i32, delta_x: i32, delta_y: i32, modifiers: InputModifiers) {
        dispatch!(self, send_mouse_wheel(tab, x, y, delta_x, delta_y, modifiers))
    }
    pub fn send_unicode_char(&self, tab: i32, unit: u16, modifiers: InputModifiers) {
        dispatch!(self, send_unicode_char(tab, unit, modifiers))
    }
    pub fn send_key_down(&self, tab: i32, key: &KeyInput) {
        dispatch!(self, send_key_down(tab, key))
    }
    pub fn send_key_up(&self, tab: i32, key: &KeyInput, system_key: bool, modifiers: InputModifiers) {
        dispatch!(self, send_key_up(tab, key, system_key, modifiers))
    }
    pub fn send_touch(&self, tab: i32, touch: &TouchInput) {
        dispatch!(self, send_touch(tab, touch))
    }
    pub fn finish_file_chooser(&self, id: u64, paths: Option<&[std::path::PathBuf]>) {
        dispatch!(self, finish_file_chooser(id, paths))
    }
    pub fn finish_prompt(&self, id: u64, answer: &crate::prompt::Answer) {
        dispatch!(self, finish_prompt(id, answer))
    }
    pub fn forget_prompt(&self, id: u64) {
        dispatch!(self, forget_prompt(id))
    }
    pub fn finish_context_menu(&self, id: u64, command_id: Option<i32>) {
        dispatch!(self, finish_context_menu(id, command_id))
    }
    pub fn dismiss_tab_context_menus(&self, tab: i32) {
        dispatch!(self, dismiss_tab_context_menus(tab))
    }
    pub fn dismiss_all_context_menus(&self) {
        dispatch!(self, dismiss_all_context_menus())
    }
    pub fn cancel_downloads(&self) {
        dispatch!(self, cancel_downloads())
    }
    pub fn cancel_download(&self, id: u32) {
        dispatch!(self, cancel_download(id))
    }
    pub fn listed_downloads(&self) -> Vec<crate::download::Listed> {
        dispatch!(self, listed_downloads())
    }
    pub fn find(&self, tab: i32, text: &str, forward: bool, match_case: bool, next: bool) {
        dispatch!(self, find(tab, text, forward, match_case, next))
    }
    pub fn stop_finding(&self, tab: i32, clear: bool) {
        dispatch!(self, stop_finding(tab, clear))
    }
    pub fn go_to_history(&mut self, tab: i32, offset: i32) -> anyhow::Result<()> {
        dispatch!(self, go_to_history(tab, offset))
    }
    pub fn history(&self, tab: i32) -> Option<(usize, Vec<HistoryEntry>)> {
        dispatch!(self, history(tab))
    }
    pub fn downloads_available(&self) -> bool {
        dispatch!(self, downloads_available())
    }
    pub fn pause_download(&self, id: u32, pause: bool) {
        dispatch!(self, pause_download(id, pause))
    }
    pub fn download_paused(&self, id: u32) -> bool {
        dispatch!(self, download_paused(id))
    }
    pub fn cancel_save_download(&self, id: u32) {
        dispatch!(self, cancel_save_download(id))
    }
    pub fn chooser_id(&self) -> u64 {
        dispatch!(self, chooser_id())
    }
    pub fn print_to_pdf(&self, tab: i32, title: &str) -> anyhow::Result<()> {
        dispatch!(self, print_to_pdf(tab, title))
    }
    pub fn print_for_printer(
        &self,
        tab: i32,
        path: std::path::PathBuf,
        device: Option<u32>,
        title: String,
    ) -> anyhow::Result<()> {
        dispatch!(self, print_for_printer(tab, path, device, title))
    }
    pub fn set_location(&mut self, location: Option<ironrdp_rdpel::server::LocationFix>) -> anyhow::Result<()> {
        dispatch!(self, set_location(location))
    }
    pub fn set_session_view(&mut self, view: crate::location::SessionViewConfig) -> anyhow::Result<()> {
        dispatch!(self, set_session_view(view))
    }
    pub fn set_client_browser_handoff(&self, enabled: bool) {
        dispatch!(self, set_client_browser_handoff(enabled))
    }
    pub fn site_permissions(&self, origin_filter: &str) -> Vec<now_browser_pdu::NowBrowserSitePermissionEntry> {
        dispatch!(self, site_permissions(origin_filter))
    }
    pub fn set_site_permission(&self, update: &now_browser_pdu::NowBrowserSitePermissionSetMsg) -> bool {
        dispatch!(self, set_site_permission(update))
    }
    pub fn set_color_scheme(&mut self, dark: Option<bool>) {
        dispatch!(self, set_color_scheme(dark))
    }
    pub fn set_reduced_motion(&mut self, reduce: Option<bool>) {
        dispatch!(self, set_reduced_motion(reduce))
    }
    pub fn set_contrast(&mut self, contrast: Option<now_browser_pdu::NowBrowserContrast>) {
        dispatch!(self, set_contrast(contrast))
    }
    pub fn set_accept_languages(&mut self, languages: Option<&str>) {
        dispatch!(self, set_accept_languages(languages))
    }
    pub fn eval_js(&self, tab: i32, expression: &str) {
        dispatch!(self, eval_js(tab, expression))
    }
    pub fn eval_cred_js(&self, tab: i32, expression: &str) {
        dispatch!(self, eval_cred_js(tab, expression))
    }
    pub fn set_idle_override(&self, is_user_active: bool, is_screen_unlocked: bool) {
        dispatch!(self, set_idle_override(is_user_active, is_screen_unlocked))
    }
    pub fn ime_commit_text(&self, tab: i32, text: &str) {
        dispatch!(self, ime_commit_text(tab, text))
    }
    pub fn ime_set_composition(
        &self,
        tab: i32,
        text: &str,
        cursor: u32,
        spans: &[now_browser_pdu::NowBrowserCompositionSpan],
        cancel: bool,
    ) {
        dispatch!(self, ime_set_composition(tab, text, cursor, spans, cancel))
    }
    pub fn reset_session_overrides(&mut self) -> anyhow::Result<()> {
        dispatch!(self, reset_session_overrides())
    }
    pub fn adjust_zoom(&self, tab: i32, delta: i8) {
        dispatch!(self, adjust_zoom(tab, delta))
    }
    pub fn refresh_tab_zoom(&self, tab: i32) {
        dispatch!(self, refresh_tab_zoom(tab))
    }
    pub fn note_url(&self, tab: i32, url: &str) {
        dispatch!(self, note_url(tab, url))
    }
    pub fn set_zoom_percent(&self, tab: i32, percent: u32) {
        dispatch!(self, set_zoom_percent(tab, percent))
    }
    pub fn set_muted(&self, tab: i32, muted: bool) {
        dispatch!(self, set_muted(tab, muted))
    }
    pub fn exit_fullscreen(&self, tab: i32) {
        dispatch!(self, exit_fullscreen(tab))
    }
    pub fn edit(&self, tab: i32, edit: Edit) {
        dispatch!(self, edit(tab, edit))
    }
    pub fn tab_info(&self, tab: i32) -> TabInfo {
        dispatch!(self, tab_info(tab))
    }
    pub fn refresh_security(&self, tab: i32) {
        dispatch!(self, refresh_security(tab))
    }
    pub fn download_status(&self) -> String {
        dispatch!(self, download_status())
    }
    pub fn browser_id(&self, tab: i32) -> Option<i32> {
        dispatch!(self, browser_id(tab))
    }
    /// Whether this engine runs on the patched CEF runtime (`libcef`).
    pub fn uses_cef_runtime(&self) -> bool {
        dispatch!(self, uses_cef_runtime())
    }
    /// Whether this engine uses the pure-Rust in-process remote device bridge for MS-RDPECAM, MS-RDPEAI, and MS-RDPEWA.
    pub fn uses_in_process_remote_devices(&self) -> bool {
        match self {
            #[cfg(feature = "untitled")]
            Self::Untitled(_) => true,
            #[cfg(any(feature = "chromium", feature = "sanderling"))]
            _ => false,
        }
    }
    /// Returns the engine's process-private in-memory clipboard, if it provides one directly instead of via `libcef`.
    pub fn in_memory_clipboard(&self) -> Option<crate::private_clipboard::InMemoryClipboard> {
        dispatch!(self, in_memory_clipboard())
    }
    pub fn recycle(&self, buffer: Vec<u8>) {
        dispatch!(self, recycle(buffer))
    }
    pub fn poll(&mut self) -> anyhow::Result<Vec<Event>> {
        dispatch!(self, poll())
    }
    pub fn shutdown(self) -> anyhow::Result<()> {
        match self {
            #[cfg(feature = "chromium")]
            Self::Chromium(inner) => inner.shutdown(),
            #[cfg(feature = "sanderling")]
            Self::Sanderling(inner) => inner.shutdown(),
            #[cfg(feature = "untitled")]
            Self::Untitled(inner) => inner.shutdown(),
        }
    }
}
