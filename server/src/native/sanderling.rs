//! Sanderling (pure-Rust Servo) browser engine backend for `ironrdp-browser`.
//!
//! Renders tabs offscreen via [`SoftwareRenderingContext`], routes decoded audio to RDPSND via
//! `sanderling::embed::set_audio_output_factory`, routes downloads through RDPDR / NOW-BROWSER DVC `PUSH` / save
//! fallbacks, bridges isolated-world credentials (`0x2C`), Web Notifications (`0x27`), Media Session (`0x29`),
//! permissions, JS dialogs, HTTP auth, context menus, file pickers, geolocation, clipboard, find-in-page, zoom,
//! IME, touch/pen, and PDF printing.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use ironrdp_keyboard_layout::{KeyDown, KeyLocation, KeyValue, Scancode};
use ironrdp_rdpel::server::LocationFix;
use sanderling::embed::dpi::PhysicalSize;
use sanderling::embed::euclid::Scale;
use sanderling::embed::media::output::{Lost as AudioLost, Output as AudioSink};
use sanderling::embed::net::download::{Download as NetDownload, DownloadHandler, Sink as DownloadSink};
use sanderling::embed::servo::user_contents::UserScriptWorld;
use sanderling::embed::servo::{
    AuthenticationRequest, ClipboardDelegate, Code, CompositionEvent, CompositionState, ContextMenu,
    ContextMenuAction, ContextMenuElementInformationFlags, CreateNewWebViewRequest, Cursor, DeviceIntPoint,
    DeviceIntRect, DeviceIntSize, DevicePoint, EmbedderControl, EmbedderControlId, EventLoopWaker, FilePicker,
    GeolocationDelegate, GeolocationError, GeolocationPositionData, GeolocationWatchId, ImeEvent, InputEvent,
    JSValue, Key, KeyState, KeyboardEvent, LoadStatus, Location, MediaSessionEvent, MediaSessionPlaybackState,
    Modifiers, MouseButton, MouseButtonAction, MouseButtonEvent, MouseLeftViewportEvent, MouseMoveEvent, NamedKey,
    NavigationRequest, Notification, Opts, PermissionFeature, PermissionRequest, PositionRequest, PositionWatch,
    RenderingContext, Servo, ServoBuilder, SimpleDialog, SoftwareRenderingContext, StringRequest, Theme, TouchEvent,
    TouchEventType, TouchId, TouchPointerType, UserContentManager, UserScript, WebView, WebViewBuilder,
    WebViewDelegate, WebViewId, WheelDelta, WheelEvent, WheelMode, WorldDocumentId, WorldMessage,
};
use sanderling::embed::url::Url;
use sanderling::embed::{FIND_SCRIPT, HeadlessPace, init_crypto, preferences, set_audio_output_factory, write_rgba_pages_pdf};

use super::{
    Edit, Event, Found, HistoryEntry, InputModifiers, KeyInput, LaunchContext, MouseButtonKind, Permissions,
    PointerKind, Proxy, SaveDownloads, SslInfo, TabInfo, TouchInput, TouchPhase, allowed_url, http_origin_of,
    is_external_protocol_url, origin_of, zoom_level, zoom_percent,
};
use crate::cursor::CursorShape;
use crate::download::runtime::Downloads;
use crate::location::SessionViewConfig;
use crate::pump::Pump;
use crate::sound::{AudioOutput, CAPTURE_SAMPLE_RATE};

const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
const EVENT_QUEUE_SOFT_CAP: usize = 512;
const MAIN_BRIDGE_WORLD_NAME: &str = "now_browser_main";
const CRED_WORLD_NAME: &str = crate::page_bridge::CRED_WORLD_NAME;

const MENU_OPEN_LINK_NEW_TAB: i32 = 26_500;
const MENU_COPY_LINK: i32 = 26_501;
const MENU_OPEN_IMAGE_NEW_TAB: i32 = 26_502;
const MENU_COPY_IMAGE_URL: i32 = 26_503;
const MENU_PRINT: i32 = 26_504;
const MENU_OPEN_LINK_LOCAL_BROWSER: i32 = 26_505;
const MENU_CUT: i32 = 100;
const MENU_COPY: i32 = 101;
const MENU_PASTE: i32 = 102;
const MENU_SELECT_ALL: i32 = 103;
const MENU_BACK: i32 = 104;
const MENU_FORWARD: i32 = 105;
const MENU_RELOAD: i32 = 106;

#[derive(Clone)]
struct PumpWaker(Arc<Pump>);

impl EventLoopWaker for PumpWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        self.0.schedule(0);
    }
}

/// Captures decoded stereo `f32` audio from Sanderling (`sanderling-media`) and streams it to RDPSND (`AudioOutput`)
/// without touching local host speakers.
struct RdpAudioSink {
    stream_id: i32,
    rate: u32,
    sound: AudioOutput,
    muted: Arc<AtomicBool>,
    audible: Arc<AtomicUsize>,
    running: bool,
    buffered_frames: f64,
    counted: Instant,
    total_frames: u64,
    left_buf: Vec<f32>,
    right_buf: Vec<f32>,
}

impl RdpAudioSink {
    fn new(stream_id: i32, rate: u32, sound: AudioOutput, muted: Arc<AtomicBool>, audible: Arc<AtomicUsize>) -> Self {
        Self {
            stream_id,
            rate: rate.max(8_000),
            sound,
            muted,
            audible,
            running: false,
            buffered_frames: 0.0,
            counted: Instant::now(),
            total_frames: 0,
            left_buf: Vec::new(),
            right_buf: Vec::new(),
        }
    }

    fn advance_clock(&mut self) -> f64 {
        let now = Instant::now();
        if self.running {
            let played = now.duration_since(self.counted).as_secs_f64() * f64::from(self.rate);
            self.buffered_frames = (self.buffered_frames - played).max(0.0);
        }
        self.counted = now;
        self.buffered_frames
    }
}

impl Drop for RdpAudioSink {
    fn drop(&mut self) {
        if self.running {
            self.audible.fetch_sub(1, Ordering::Relaxed);
        }
        self.sound.remove_tab(self.stream_id);
    }
}

impl AudioSink for RdpAudioSink {
    fn room(&mut self) -> Result<usize, AudioLost> {
        let capacity = 0.2 * f64::from(self.rate);
        Ok((capacity - self.advance_clock()).max(0.0) as usize)
    }

    fn write(&mut self, frames: &[[f32; 2]]) -> Result<(), AudioLost> {
        self.advance_clock();
        self.buffered_frames += frames.len() as f64;
        if frames.is_empty() || !self.sound.is_enabled() || self.muted.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.left_buf.clear();
        self.right_buf.clear();
        if self.rate == CAPTURE_SAMPLE_RATE {
            self.left_buf.reserve(frames.len());
            self.right_buf.reserve(frames.len());
            for &[l, r] in frames {
                self.left_buf.push(l);
                self.right_buf.push(r);
            }
        } else {
            let out_len = ((frames.len() as u64 * u64::from(CAPTURE_SAMPLE_RATE)) / u64::from(self.rate)).max(1) as usize;
            self.left_buf.reserve(out_len);
            self.right_buf.reserve(out_len);
            let ratio = frames.len() as f64 / out_len as f64;
            for i in 0..out_len {
                let pos = i as f64 * ratio;
                let idx = (pos as usize).min(frames.len() - 1);
                let next = (idx + 1).min(frames.len() - 1);
                let frac = (pos - idx as f64) as f32;
                let l = frames[idx][0] + (frames[next][0] - frames[idx][0]) * frac;
                let r = frames[idx][1] + (frames[next][1] - frames[idx][1]) * frac;
                self.left_buf.push(l);
                self.right_buf.push(r);
            }
        }
        let pts_ms = ((self.total_frames * 1_000) / u64::from(CAPTURE_SAMPLE_RATE)) as i64;
        self.total_frames = self.total_frames.saturating_add(self.left_buf.len() as u64);
        self.sound
            .push_planar_f32(self.stream_id, &[&self.left_buf, &self.right_buf], self.left_buf.len(), pts_ms);
        Ok(())
    }

    fn delay(&mut self) -> Duration {
        Duration::from_secs_f64(self.advance_clock() / f64::from(self.rate))
    }

    fn start(&mut self) {
        self.advance_clock();
        if !self.running {
            self.running = true;
            self.audible.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn stop(&mut self) {
        self.advance_clock();
        if self.running {
            self.running = false;
            self.audible.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn clear(&mut self) {
        self.buffered_frames = 0.0;
    }
}

/// Bridges `net::download::DownloadHandler` into `devolutions-browser`'s RDPDR `DL` and NOW-BROWSER DVC `PUSH`
/// download managers.
struct SanderlingDownloadBridge {
    downloads: Downloads,
    dvc_downloads: crate::dvc_transfer::DvcPushDownloadManager,
    next_id: AtomicU32,
    cancelled: Arc<Mutex<BTreeSet<u32>>>,
    paused: Arc<Mutex<BTreeSet<u32>>>,
    pump: Arc<Pump>,
}

enum ActiveDownloadTarget {
    Rdpdr { id: u32, downloads: Downloads },
    DvcPush { id: u32, dvc: crate::dvc_transfer::DvcPushDownloadManager },
}

struct SanderlingDownloadSink {
    target: ActiveDownloadTarget,
    file: Option<File>,
    received: u64,
    total: Option<u64>,
    cancelled: Arc<Mutex<BTreeSet<u32>>>,
    paused: Arc<Mutex<BTreeSet<u32>>>,
    pump: Arc<Pump>,
}

impl DownloadSink for SanderlingDownloadSink {
    fn write(&mut self, bytes: &[u8]) -> bool {
        if !self.is_wanted() {
            return false;
        }
        let Some(file) = self.file.as_mut() else {
            return false;
        };
        if file.write_all(bytes).is_err() {
            return false;
        }
        self.received = self.received.saturating_add(bytes.len() as u64);
        match &self.target {
            ActiveDownloadTarget::Rdpdr { id, downloads } => {
                downloads.progress(*id, self.received, false, false);
                if downloads.should_cancel(*id) {
                    return false;
                }
            }
            ActiveDownloadTarget::DvcPush { id, dvc } => {
                let is_paused = self.paused.lock().expect("paused lock").contains(id);
                if dvc.on_cef_progress(*id, self.received, self.total, is_paused, false, false) {
                    return false;
                }
            }
        }
        self.pump.schedule(0);
        true
    }

    fn is_wanted(&self) -> bool {
        let id = match &self.target {
            ActiveDownloadTarget::Rdpdr { id, .. } | ActiveDownloadTarget::DvcPush { id, .. } => *id,
        };
        if self.cancelled.lock().expect("cancelled lock").contains(&id) {
            return false;
        }
        match &self.target {
            ActiveDownloadTarget::Rdpdr { downloads, .. } => !downloads.should_cancel(id),
            ActiveDownloadTarget::DvcPush { .. } => true,
        }
    }

    fn finish(mut self: Box<Self>, result: Result<(), String>) {
        if let Some(file) = self.file.take() {
            let _ = file.sync_all();
        }
        let ok = result.is_ok() && self.is_wanted();
        match &self.target {
            ActiveDownloadTarget::Rdpdr { id, downloads } => {
                downloads.progress(*id, self.received, ok, !ok);
                self.cancelled.lock().expect("cancelled lock").remove(id);
                self.paused.lock().expect("paused lock").remove(id);
            }
            ActiveDownloadTarget::DvcPush { id, dvc } => {
                let _ = dvc.on_cef_progress(*id, self.received, self.total, false, ok, !ok);
                self.cancelled.lock().expect("cancelled lock").remove(id);
                self.paused.lock().expect("paused lock").remove(id);
            }
        }
        self.pump.schedule(0);
    }
}

impl DownloadHandler for SanderlingDownloadBridge {
    fn start(&self, download: NetDownload) -> Option<Box<dyn DownloadSink>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let raw_url = download.url.as_str();
        let origin = http_origin_of(raw_url).unwrap_or_default();
        let name = suggested_download_name(&download);
        let total = download.length;

        let (target, path) = if self.downloads.available().is_ok() {
            let path = self.downloads.begin_with_origin(id, &name, &origin).ok()?;
            self.downloads.set_total(id, total);
            (
                ActiveDownloadTarget::Rdpdr {
                    id,
                    downloads: self.downloads.clone(),
                },
                path,
            )
        } else if self.dvc_downloads.available() {
            let path = self.dvc_downloads.begin(id, &name, &origin).ok()?;
            (
                ActiveDownloadTarget::DvcPush {
                    id,
                    dvc: self.dvc_downloads.clone(),
                },
                path,
            )
        } else {
            return None;
        };

        let file = File::create(&path).ok()?;
        self.pump.schedule(0);
        Some(Box::new(SanderlingDownloadSink {
            target,
            file: Some(file),
            received: 0,
            total,
            cancelled: Arc::clone(&self.cancelled),
            paused: Arc::clone(&self.paused),
            pump: Arc::clone(&self.pump),
        }))
    }
}

fn suggested_download_name(download: &NetDownload) -> String {
    if let Some(name) = download.name.as_deref().filter(|s| !s.trim().is_empty()) {
        return name.trim().to_owned();
    }
    if let Some(disp) = download.disposition.as_deref()
        && let Ok(text) = std::str::from_utf8(disp)
        && let Some(pos) = text.to_ascii_lowercase().find("filename=")
    {
        let raw = text[pos + 9..]
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .trim_matches('"');
        if !raw.is_empty() {
            return raw.to_owned();
        }
    }
    if let Some(seg) = download
        .url
        .as_url()
        .path_segments()
        .and_then(|mut segs| segs.next_back())
        .filter(|s| !s.is_empty())
    {
        return seg.to_owned();
    }
    "download".to_owned()
}

/// Bridges Servo's `GeolocationDelegate` directly to the RDPEL `LocationFix` pushed by the RDP client.
struct RdpGeolocationDelegate {
    location: Rc<RefCell<Option<LocationFix>>>,
    watches: Rc<RefCell<Vec<(GeolocationWatchId, PositionWatch)>>>,
}

impl RdpGeolocationDelegate {
    fn to_servo_position(fix: &LocationFix) -> GeolocationPositionData {
        GeolocationPositionData {
            latitude: fix.latitude,
            longitude: fix.longitude,
            accuracy: fix.horizontal_accuracy.unwrap_or(25.0).max(1.0),
            altitude: Some(f64::from(fix.altitude)),
            altitude_accuracy: None,
            heading: fix.heading,
            speed: fix.speed,
        }
    }

    fn push_update(&self, fix: Option<&LocationFix>) {
        let watches = self.watches.borrow();
        for (_, watch) in watches.iter() {
            match fix {
                Some(fix) => watch.update(Self::to_servo_position(fix)),
                None => watch.error(GeolocationError::position_unavailable(
                    "Client location is unavailable.",
                )),
            }
        }
    }
}

impl GeolocationDelegate for RdpGeolocationDelegate {
    fn request_position(&self, _webview: WebView, request: PositionRequest) {
        match self.location.borrow().as_ref() {
            Some(fix) => request.success(Self::to_servo_position(fix)),
            None => request.failure(GeolocationError::position_unavailable(
                "Client location is unavailable.",
            )),
        }
    }

    fn start_watch(&self, _webview: WebView, watch: PositionWatch) {
        if let Some(fix) = self.location.borrow().as_ref() {
            watch.update(Self::to_servo_position(fix));
        }
        let id = watch.id();
        let mut watches = self.watches.borrow_mut();
        watches.retain(|(existing, _)| existing != &id);
        watches.push((id, watch));
    }

    fn stop_watch(&self, _webview: WebView, id: &GeolocationWatchId) {
        self.watches.borrow_mut().retain(|(existing, _)| existing != id);
    }
}

/// Fixed-rule proxy chooser installed from `--proxy-server` / `--proxy-bypass-list`.
struct FixedProxyChooser {
    rules: sanderling::embed::net::proxy::Rules,
}

impl sanderling::embed::net::proxy::Chooser for FixedProxyChooser {
    fn choose(&self, url: &Url) -> sanderling::embed::net::proxy::Choice {
        sanderling::embed::net::proxy::Choice::Now(self.rules.routes(url))
    }
}

/// Parses Chromium-style `--proxy-server` and `--proxy-bypass-list` values into Sanderling `net::proxy::Rules`.
fn parse_chromium_proxy_rules(proxy: &Proxy) -> sanderling::embed::net::proxy::Rules {
    use sanderling::embed::net::proxy::{Bypass, Kind, Route, Routes, Rules, Server};

    let through = |server: Option<Server>| -> Option<Routes> { Some([Route::Through(server?)].into()) };
    let is_between = |c: char| c == ';' || c.is_whitespace();
    let mut rules = Rules::default();
    for entry in proxy.server.split(is_between).filter(|s| !s.is_empty()) {
        match entry.split_once('=') {
            Some((scheme, spec)) => {
                let read = |kind| through(Server::parse(spec, kind));
                match scheme.to_ascii_lowercase().as_str() {
                    "http" => rules.http = read(Kind::Http),
                    "https" => rules.https = read(Kind::Http),
                    "socks" | "socks4" => rules.other = read(Kind::Socks4),
                    "socks5" => rules.other = read(Kind::Socks5),
                    _ => {}
                }
            }
            None => rules.other = through(Server::parse(entry, Kind::Http)),
        }
    }
    if let Some(bypass) = proxy.bypass_list.as_deref() {
        rules.bypass = bypass
            .split(|c| is_between(c) || c == ',')
            .filter_map(Bypass::parse)
            .collect();
    }
    rules
}

/// Bridges Servo's `ClipboardDelegate` to the server's process-private [`crate::private_clipboard::InMemoryClipboard`]
/// without ever reading or writing the host OS clipboard.
struct RdpClipboardDelegate {
    clipboard: crate::private_clipboard::InMemoryClipboard,
    pump: Arc<Pump>,
}

impl ClipboardDelegate for RdpClipboardDelegate {
    fn clear(&self, _webview: WebView) {
        self.clipboard.clear();
        self.pump.schedule(0);
    }

    fn get_text(&self, _webview: WebView, request: StringRequest) {
        request.success(self.clipboard.get_text());
    }

    fn set_text(&self, _webview: WebView, new_contents: String) {
        self.clipboard.set_text(new_contents);
        self.pump.schedule(0);
    }
}

enum OpenPrompt {
    Dialog(SimpleDialog),
    Permission {
        tab: i32,
        request: PermissionRequest,
        origin: String,
        feature: PermissionFeature,
    },
    Auth(AuthenticationRequest),
}

struct OpenContextMenu {
    tab: i32,
    menu: ContextMenu,
    link_url: Option<String>,
    image_url: Option<String>,
    actions: BTreeMap<i32, ContextMenuAction>,
}

struct MediaState {
    title: String,
    artist: String,
    album: String,
    playback: &'static str,
    duration_ms: u64,
    position_ms: u64,
    rate: f64,
}

impl Default for MediaState {
    fn default() -> Self {
        Self {
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            playback: "none",
            duration_ms: 0,
            position_ms: 0,
            rate: 1.0,
        }
    }
}

struct Tab {
    webview: WebView,
    url: String,
    title: String,
    loading: bool,
    history: Vec<HistoryEntry>,
    history_index: usize,
    zoom_percent: u32,
    muted: bool,
    ssl: Option<SslInfo>,
    media: MediaState,
    prev_bgra: Vec<u8>,
    painted_generation: Option<(u64, u16, u16)>,
    cred_doc: Option<WorldDocumentId>,
    cred_waiting: Option<StringRequest>,
    cred_queue: VecDeque<String>,
    /// Tracks whether `show_embedder_control(Tooltip)` is active so `hide_embedder_control` clears it.
    tooltip_id: Option<EmbedderControlId>,
}

struct SharedState {
    this: Weak<Self>,
    tabs: RefCell<BTreeMap<i32, Tab>>,
    webview_to_tab: RefCell<BTreeMap<WebViewId, i32>>,
    active_tab: Cell<Option<i32>>,
    events: Rc<RefCell<VecDeque<Event>>>,
    buffers: Rc<RefCell<Vec<Vec<u8>>>>,
    permissions: Rc<Permissions>,
    site_permission_overrides: Rc<RefCell<BTreeMap<(String, u16), now_browser_pdu::NowBrowserSitePermissionSetting>>>,
    client_browser_handoff: Rc<Cell<bool>>,
    file_pickers: RefCell<BTreeMap<u64, FilePicker>>,
    next_chooser_id: Cell<u64>,
    prompts: RefCell<BTreeMap<u64, OpenPrompt>>,
    next_prompt_id: Cell<u64>,
    context_menus: RefCell<BTreeMap<u64, OpenContextMenu>>,
    next_menu_id: Cell<u64>,
    frame_ready: Cell<bool>,
    size: Cell<(u16, u16)>,
    generation: Cell<u64>,
    scale: Cell<f32>,
    pump: Arc<Pump>,
    leaving: RefCell<Vec<WebView>>,
}

impl SharedState {
    fn tab_of(&self, webview: &WebView) -> Option<i32> {
        self.webview_to_tab.borrow().get(&webview.id()).copied()
    }

    fn emit(&self, event: Event) {
        push_event(&self.events, event);
        self.pump.schedule(0);
    }

    fn next_prompt_id(&self) -> u64 {
        let id = self.next_prompt_id.get().wrapping_add(1).max(1);
        self.next_prompt_id.set(id);
        id
    }

    fn next_chooser_id(&self) -> u64 {
        let id = self.next_chooser_id.get().wrapping_add(1).max(1);
        self.next_chooser_id.set(id);
        id
    }

    fn next_menu_id(&self) -> u64 {
        let id = self.next_menu_id.get().wrapping_add(1).max(1);
        self.next_menu_id.set(id);
        id
    }

    fn publish_media(&self, tab: i32, media: &MediaState) {
        let payload = if media.playback == "none" && media.title.is_empty() {
            serde_json::json!({ "kind": "media_cleared" }).to_string()
        } else {
            serde_json::json!({
                "kind": "media_session",
                "playback": media.playback,
                "title": media.title,
                "artist": media.artist,
                "album": media.album,
                "durationMs": media.duration_ms,
                "positionMs": media.position_ms,
                "rate": media.rate,
                "actions": ["play", "pause", "stop", "seekto", "seekbackward", "seekforward", "previoustrack", "nexttrack"],
            })
            .to_string()
        };
        self.emit(Event::PageBridge {
            tab,
            from_isolated_world: false,
            payload,
        });
    }
}

impl WebViewDelegate for SharedState {
    fn notify_new_frame_ready(&self, webview: WebView) {
        if let Some(tab) = self.tab_of(&webview)
            && self.active_tab.get() == Some(tab)
        {
            self.frame_ready.set(true);
            self.pump.schedule(0);
        }
    }

    fn notify_url_changed(&self, webview: WebView, url: Url) {
        let Some(tab) = self.tab_of(&webview) else {
            return;
        };
        let url_str = url.to_string();
        if let Some(entry) = self.tabs.borrow_mut().get_mut(&tab) {
            entry.url = url_str.clone();
            entry.ssl = Some(ssl_info_for_url(&url_str));
        }
        self.emit(Event::Url(tab, url_str));
    }

    fn notify_page_title_changed(&self, webview: WebView, title: Option<String>) {
        let Some(tab) = self.tab_of(&webview) else {
            return;
        };
        let title = title.unwrap_or_default();
        if let Some(entry) = self.tabs.borrow_mut().get_mut(&tab) {
            entry.title = title.clone();
        }
        self.emit(Event::Title(tab, title));
    }

    fn notify_status_text_changed(&self, webview: WebView, status: Option<String>) {
        if let Some(tab) = self.tab_of(&webview) {
            self.emit(Event::StatusText(tab, status.unwrap_or_default()));
        }
    }

    fn notify_load_status_changed(&self, webview: WebView, status: LoadStatus) {
        let Some(tab) = self.tab_of(&webview) else {
            return;
        };
        let loading = matches!(status, LoadStatus::Started | LoadStatus::HeadParsed);
        let progress = match status {
            LoadStatus::Started => 150,
            LoadStatus::HeadParsed => 600,
            LoadStatus::Complete | LoadStatus::Stopped => 1000,
        };
        if let Some(entry) = self.tabs.borrow_mut().get_mut(&tab) {
            entry.loading = loading;
        }
        if status == LoadStatus::Started {
            self.emit(Event::DocumentCommit(tab));
        }
        self.emit(Event::LoadProgress(tab, progress));
        self.emit(Event::Loading(
            tab,
            loading,
            webview.can_go_back(),
            webview.can_go_forward(),
        ));
    }

    fn notify_cursor_changed(&self, webview: WebView, cursor: Cursor) {
        if let Some(tab) = self.tab_of(&webview) {
            self.emit(Event::Cursor(tab, CursorShape::from_servo(cursor)));
        }
    }

    fn notify_favicon_changed(&self, webview: WebView) {
        let Some(tab) = self.tab_of(&webview) else {
            return;
        };
        let Some(favicon) = webview.favicon() else {
            return;
        };
        let width = favicon.width;
        let height = favicon.height;
        if width == 0 || height == 0 || width > 256 || height > 256 {
            return;
        }
        let rgba = favicon.data();
        if rgba.len() != (width as usize).saturating_mul(height as usize).saturating_mul(4) {
            return;
        }
        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            if let Ok(mut writer) = encoder.write_header() {
                if writer.write_image_data(rgba).is_err() {
                    return;
                }
            } else {
                return;
            }
        }
        if let (Ok(w), Ok(h)) = (u16::try_from(width), u16::try_from(height)) {
            self.emit(Event::Favicon {
                tab,
                width: w,
                height: h,
                png: png_bytes,
            });
        }
    }

    fn notify_history_changed(&self, webview: WebView, entries: Vec<Url>, current: usize) {
        let Some(tab) = self.tab_of(&webview) else {
            return;
        };
        if let Some(entry) = self.tabs.borrow_mut().get_mut(&tab) {
            entry.history = entries
                .into_iter()
                .map(|u| {
                    let s = u.to_string();
                    HistoryEntry {
                        title: if s == entry.url && !entry.title.is_empty() {
                            entry.title.clone()
                        } else {
                            s.clone()
                        },
                        url: s,
                    }
                })
                .collect();
            entry.history_index = current.min(entry.history.len().saturating_sub(1));
        }
    }

    fn notify_fullscreen_state_changed(&self, webview: WebView, is_fullscreen: bool) {
        if let Some(tab) = self.tab_of(&webview) {
            self.emit(Event::Fullscreen(tab, is_fullscreen));
        }
    }

    fn notify_closed(&self, webview: WebView) {
        if let Some(tab) = self.tab_of(&webview) {
            self.emit(Event::Closed(tab));
        }
    }

    fn notify_crashed(&self, webview: WebView, reason: String, _backtrace: Option<String>) {
        if let Some(tab) = self.tab_of(&webview) {
            tracing::warn!(tab, %reason, "Sanderling tab crashed");
            self.emit(Event::Crashed(tab));
            self.emit(Event::Error(tab, format!("Tab crashed ({reason}); reload to recover")));
        }
    }

    fn notify_print_requested(&self, webview: WebView) {
        if let Some(tab) = self.tab_of(&webview) {
            self.emit(Event::PrintTab(tab));
        }
    }

    fn notify_media_session_event(&self, webview: WebView, event: MediaSessionEvent) {
        let Some(tab) = self.tab_of(&webview) else {
            return;
        };
        let mut tabs = self.tabs.borrow_mut();
        let Some(entry) = tabs.get_mut(&tab) else {
            return;
        };
        match event {
            MediaSessionEvent::SetMetadata(meta) => {
                entry.media.title = meta.title;
                entry.media.artist = meta.artist;
                entry.media.album = meta.album;
            }
            MediaSessionEvent::PlaybackStateChange(state) => {
                entry.media.playback = match state {
                    MediaSessionPlaybackState::Playing => "playing",
                    MediaSessionPlaybackState::Paused => "paused",
                    MediaSessionPlaybackState::None_ => "none",
                };
            }
            MediaSessionEvent::SetPositionState(pos) => {
                entry.media.duration_ms = (pos.duration.max(0.0) * 1000.0) as u64;
                entry.media.position_ms = (pos.position.max(0.0) * 1000.0) as u64;
                entry.media.rate = pos.playback_rate;
            }
        }
        self.publish_media(tab, &entry.media);
    }

    fn show_notification(&self, webview: WebView, notification: Notification) {
        let Some(tab) = self.tab_of(&webview) else {
            return;
        };
        let id = now_browser_pdu::now_proto_pdu::Uuid::new_v4().to_string();
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let payload = serde_json::json!({
            "kind": "notification_show",
            "id": id,
            "title": notification.title,
            "body": notification.body,
            "lang": notification.language,
            "silent": notification.silent.unwrap_or(false),
            "requireInteraction": notification.require_interaction,
            "timestamp": ts,
        })
        .to_string();
        self.emit(Event::PageBridge {
            tab,
            from_isolated_world: false,
            payload,
        });
    }

    fn request_navigation(&self, webview: WebView, request: NavigationRequest) {
        let url_str = request.url.to_string();
        if allowed_url(&url_str) || url_str.starts_with("data:") || url_str.starts_with("blob:") {
            request.allow();
            return;
        }
        if is_external_protocol_url(&url_str)
            && let Some(tab) = self.tab_of(&webview)
        {
            self.emit(Event::ExternalProtocol { tab, url: url_str });
        }
        request.deny();
    }

    fn request_create_new(&self, _parent: WebView, request: CreateNewWebViewRequest) {
        if let Some(url) = &request.url {
            let url_str = url.to_string();
            if allowed_url(&url_str) {
                self.emit(Event::Open(url_str));
            }
        }
    }

    fn request_permission(&self, webview: WebView, request: PermissionRequest) {
        let Some(tab) = self.tab_of(&webview) else {
            request.deny();
            return;
        };
        let url = webview.url().map(|u| u.to_string()).unwrap_or_default();
        let origin = origin_of(&url);
        let feature = request.feature();
        let (perm_kind, setting_key, host_allowed, should_prompt) = match feature {
            PermissionFeature::Geolocation => (
                crate::prompt::Permission::Location,
                now_browser_pdu::NowBrowserPermission::LOCATION.0,
                self.permissions.location.allows(&url),
                self.permissions.prompt_location,
            ),
            PermissionFeature::Camera => (
                crate::prompt::Permission::Camera,
                now_browser_pdu::NowBrowserPermission::CAMERA.0,
                self.permissions.media.allows(&url),
                self.permissions.prompt_media,
            ),
            PermissionFeature::Microphone => (
                crate::prompt::Permission::Microphone,
                now_browser_pdu::NowBrowserPermission::MICROPHONE.0,
                self.permissions.media.allows(&url),
                self.permissions.prompt_media,
            ),
            PermissionFeature::Notifications => (
                crate::prompt::Permission::Notifications,
                now_browser_pdu::NowBrowserPermission::NOTIFICATIONS.0,
                false,
                true,
            ),
            _ => {
                request.deny();
                return;
            }
        };

        if let Some(canonical) = http_origin_of(&url)
            && let Some(override_setting) = self
                .site_permission_overrides
                .borrow()
                .get(&(canonical, setting_key))
                .copied()
        {
            match override_setting {
                now_browser_pdu::NowBrowserSitePermissionSetting::ALLOW => {
                    request.allow();
                    return;
                }
                now_browser_pdu::NowBrowserSitePermissionSetting::BLOCK => {
                    request.deny();
                    return;
                }
                _ => {}
            }
        }

        if host_allowed {
            request.allow();
            return;
        }
        if !should_prompt {
            request.deny();
            return;
        }
        let id = self.next_prompt_id();
        self.prompts.borrow_mut().insert(
            id,
            OpenPrompt::Permission {
                tab,
                request,
                origin: origin.clone(),
                feature,
            },
        );
        self.emit(Event::Prompt(crate::prompt::Request {
            id,
            tab,
            origin,
            kind: crate::prompt::Kind::Permission {
                permissions: vec![perm_kind],
            },
        }));
    }

    fn request_authentication(&self, webview: WebView, request: AuthenticationRequest) {
        let Some(tab) = self.tab_of(&webview) else {
            return;
        };
        let url_str = request.url().as_str();
        let origin = origin_of(url_str);
        let proxy = request.for_proxy();
        let insecure = !url_str.starts_with("https://");
        let id = self.next_prompt_id();
        self.prompts.borrow_mut().insert(id, OpenPrompt::Auth(request));
        self.emit(Event::Prompt(crate::prompt::Request {
            id,
            tab,
            origin,
            kind: crate::prompt::Kind::HttpAuth {
                realm: String::new(),
                scheme: String::new(),
                proxy,
                failed: false,
                insecure,
            },
        }));
    }

    fn show_embedder_control(&self, webview: WebView, control: EmbedderControl) {
        let Some(tab) = self.tab_of(&webview) else {
            return;
        };
        match control {
            EmbedderControl::SimpleDialog(dialog) => {
                let url = webview.url().map(|u| u.to_string()).unwrap_or_default();
                let origin = origin_of(&url);
                let kind = match &dialog {
                    SimpleDialog::Alert(a) => crate::prompt::Kind::Alert {
                        message: a.message().to_owned(),
                    },
                    SimpleDialog::Confirm(c) => crate::prompt::Kind::Confirm {
                        message: c.message().to_owned(),
                    },
                    SimpleDialog::Prompt(p) => crate::prompt::Kind::Prompt {
                        message: p.message().to_owned(),
                        default: p.current_value().to_owned(),
                    },
                };
                let id = self.next_prompt_id();
                self.prompts.borrow_mut().insert(id, OpenPrompt::Dialog(dialog));
                self.emit(Event::Prompt(crate::prompt::Request { id, tab, origin, kind }));
            }
            EmbedderControl::FilePicker(picker) => {
                let id = self.next_chooser_id();
                let mode = if picker.select_directory() {
                    crate::files::Mode::Folder
                } else if picker.allow_select_multiple() {
                    crate::files::Mode::OpenMultiple
                } else {
                    crate::files::Mode::Open
                };
                let accept = picker
                    .filter_patterns()
                    .iter()
                    .map(|p| format!(".{}", p.0.trim_start_matches('.')))
                    .collect();
                self.file_pickers.borrow_mut().insert(id, picker);
                self.emit(Event::FileChooser(crate::files::Request {
                    id,
                    tab,
                    mode,
                    title: String::new(),
                    accept,
                    name: String::new(),
                }));
            }
            EmbedderControl::ContextMenu(menu) => {
                let pos = menu.position();
                let info = menu.element_info();
                let link_url = info.link_url.as_ref().map(ToString::to_string);
                let image_url = info.image_url.as_ref().map(ToString::to_string);
                let (items, actions) = build_servo_context_menu(
                    &webview,
                    &menu,
                    self.client_browser_handoff.get(),
                );
                let id = self.next_menu_id();
                self.context_menus.borrow_mut().insert(
                    id,
                    OpenContextMenu {
                        tab,
                        menu,
                        link_url,
                        image_url,
                        actions,
                    },
                );
                self.emit(Event::ContextMenu(crate::chrome::ContextMenuRequest {
                    id,
                    tab,
                    x: pos.min.x,
                    y: pos.min.y,
                    items,
                }));
            }
            EmbedderControl::Tooltip(tip) => {
                if let Some(entry) = self.tabs.borrow_mut().get_mut(&tab) {
                    entry.tooltip_id = Some(tip.id);
                }
                self.emit(Event::Tooltip(tab, tip.text));
            }
            EmbedderControl::InputMethod(ime) => {
                let r = ime.position();
                self.emit(Event::CaretRect(
                    tab,
                    now_browser_pdu::NowBrowserRect {
                        x: r.min.x,
                        y: r.min.y,
                        width: r.width().max(0) as u32,
                        height: r.height().max(0) as u32,
                    },
                ));
            }
            EmbedderControl::SelectElement(_) | EmbedderControl::ColorPicker(_) => {}
        }
    }

    fn hide_embedder_control(&self, webview: WebView, control_id: EmbedderControlId) {
        let Some(tab) = self.tab_of(&webview) else {
            return;
        };
        if let Some(entry) = self.tabs.borrow_mut().get_mut(&tab)
            && entry.tooltip_id == Some(control_id)
        {
            entry.tooltip_id = None;
            self.emit(Event::Tooltip(tab, String::new()));
        }
    }

    fn handle_world_message(&self, webview: WebView, message: WorldMessage, request: StringRequest) {
        let Some(tab) = self.tab_of(&webview) else {
            request.failure("unknown tab".into());
            return;
        };
        if message.world == MAIN_BRIDGE_WORLD_NAME {
            request.success(String::new());
            if message.body.len() <= 65_536 {
                self.emit(Event::PageBridge {
                    tab,
                    from_isolated_world: false,
                    payload: message.body,
                });
            }
            return;
        }
        if message.world != CRED_WORLD_NAME {
            request.failure("unknown world".into());
            return;
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&message.body)
            && val.get("kind").and_then(|v| v.as_str()) == Some("cred_poll")
        {
            let mut tabs = self.tabs.borrow_mut();
            if let Some(entry) = tabs.get_mut(&tab) {
                entry.cred_doc = Some(message.document);
                if let Some(cmd) = entry.cred_queue.pop_front() {
                    request.success(cmd);
                } else {
                    entry.cred_waiting = Some(request);
                }
            } else {
                request.failure("tab closed".into());
            }
            return;
        }
        request.success(String::new());
        if message.body.len() <= 65_536 {
            self.emit(Event::PageBridge {
                tab,
                from_isolated_world: true,
                payload: message.body,
            });
        }
    }
}

fn push_menu_item(
    items: &mut Vec<crate::chrome::ContextMenuItem>,
    command_id: i32,
    label: &str,
    enabled: bool,
    separator_before: bool,
) {
    if items.len() < crate::chrome::CONTEXT_MENU_SLOTS {
        items.push(crate::chrome::ContextMenuItem {
            command_id,
            label: label.to_owned(),
            enabled,
            separator_before,
        });
    }
}

fn build_servo_context_menu(
    webview: &WebView,
    menu: &ContextMenu,
    client_browser_handoff: bool,
) -> (Vec<crate::chrome::ContextMenuItem>, BTreeMap<i32, ContextMenuAction>) {
    let mut items = Vec::new();
    let mut actions = BTreeMap::new();

    let info = menu.element_info();
    if info.flags.contains(ContextMenuElementInformationFlags::Link)
        && let Some(link) = info.link_url.as_ref()
    {
        let link_str = link.as_str();
        if allowed_url(link_str) {
            push_menu_item(&mut items, MENU_OPEN_LINK_NEW_TAB, "Open link in new tab", true, false);
            if client_browser_handoff && (link_str.starts_with("http://") || link_str.starts_with("https://")) {
                push_menu_item(
                    &mut items,
                    MENU_OPEN_LINK_LOCAL_BROWSER,
                    "Open link in local browser",
                    true,
                    false,
                );
            }
            push_menu_item(&mut items, MENU_COPY_LINK, "Copy link address", true, false);
        }
    }
    if info.flags.contains(ContextMenuElementInformationFlags::Image)
        && let Some(img) = info.image_url.as_ref()
        && allowed_url(img.as_str())
    {
        let sep = !items.is_empty();
        push_menu_item(&mut items, MENU_OPEN_IMAGE_NEW_TAB, "Open image in new tab", true, sep);
        push_menu_item(&mut items, MENU_COPY_IMAGE_URL, "Copy image address", true, false);
    }

    let editable = info.flags.contains(ContextMenuElementInformationFlags::EditableText);
    let selection = info.flags.contains(ContextMenuElementInformationFlags::Selection);
    if editable || selection {
        let sep = !items.is_empty();
        let mut added = false;
        if editable {
            push_menu_item(&mut items, MENU_CUT, "Cut", true, sep);
            actions.insert(MENU_CUT, ContextMenuAction::Cut);
            added = true;
        }
        push_menu_item(&mut items, MENU_COPY, "Copy", true, sep && !added);
        actions.insert(MENU_COPY, ContextMenuAction::Copy);
        if editable {
            push_menu_item(&mut items, MENU_PASTE, "Paste", true, false);
            actions.insert(MENU_PASTE, ContextMenuAction::Paste);
        }
        push_menu_item(&mut items, MENU_SELECT_ALL, "Select all", true, false);
        actions.insert(MENU_SELECT_ALL, ContextMenuAction::SelectAll);
    }

    let sep = !items.is_empty();
    push_menu_item(&mut items, MENU_BACK, "Back", webview.can_go_back(), sep);
    actions.insert(MENU_BACK, ContextMenuAction::GoBack);
    push_menu_item(&mut items, MENU_FORWARD, "Forward", webview.can_go_forward(), false);
    actions.insert(MENU_FORWARD, ContextMenuAction::GoForward);
    push_menu_item(&mut items, MENU_RELOAD, "Reload", true, false);
    actions.insert(MENU_RELOAD, ContextMenuAction::Reload);
    push_menu_item(&mut items, MENU_PRINT, "Print…", true, true);

    (items, actions)
}

fn ssl_info_for_url(url: &str) -> SslInfo {
    if url.starts_with("https://") {
        let host = url
            .strip_prefix("https://")
            .unwrap_or_default()
            .split(['/', '?', '#', ':'])
            .next()
            .unwrap_or_default();
        SslInfo {
            secure: true,
            cert_errors: false,
            mixed_content: false,
            subject: host.to_owned(),
            issuer: "TLS".to_owned(),
        }
    } else {
        SslInfo::default()
    }
}

fn push_event(events: &Rc<RefCell<VecDeque<Event>>>, event: Event) {
    let mut queue = events.borrow_mut();
    if queue.len() >= EVENT_QUEUE_SOFT_CAP {
        queue.pop_front();
    }
    queue.push_back(event);
}

/// Builds the main-world bridge script (Web Notifications `0x27` + Media Session `0x29`) wired to Sanderling's
/// `globalThis.__sanderlingHost` IPC channel.
fn build_sanderling_main_bridge_script() -> String {
    format!(
        r#"(function(){{
if(window.__nowSanderlingMainWired)return;
window.__nowSanderlingMainWired=true;
const host=globalThis.__sanderlingHost;
if(typeof host==='function'){{
  window.__nowBrowserBridge=(json)=>{{try{{host(String(json)).catch(()=>{{}});}}catch(_){{}}}};
}}
}})();
{}"#,
        crate::page_bridge::build_main_bridge_script()
    )
}

/// Builds the isolated-world credential script bridging `page_bridge::build_isolated_cred_script()` to Sanderling's
/// `globalThis.__sanderlingHost` IPC channel.
fn build_sanderling_cred_script() -> String {
    format!(
        r#"(function(){{
if(globalThis.__nowSanderlingCredWired)return;
globalThis.__nowSanderlingCredWired=true;
const host=globalThis.__sanderlingHost;
if(typeof host==='function'){{
  window.__nowBrowserCredBridge=(json)=>{{try{{host(String(json)).catch(()=>{{}});}}catch(_){{}}}};
  (async function poll(){{
    for(;;){{
      let cmd;
      try{{cmd=await host('{{"kind":"cred_poll"}}');}}catch(_){{return;}}
      if(!cmd)continue;
      try{{
        const pairs=JSON.parse(cmd);
        if(Array.isArray(pairs)&&typeof window.__nowBrowserCredFill==='function')window.__nowBrowserCredFill(pairs);
      }}catch(_){{}}
    }}
  }})();
}}
}})();
{}"#,
        crate::page_bridge::build_isolated_cred_script()
    )
}

pub struct Engine {
    servo: Servo,
    context: Rc<SoftwareRenderingContext>,
    user_content: Rc<UserContentManager>,
    geolocation: Rc<RdpGeolocationDelegate>,
    clipboard: Rc<RdpClipboardDelegate>,
    shared: Rc<SharedState>,
    downloads: Downloads,
    dvc_downloads: crate::dvc_transfer::DvcPushDownloadManager,
    save_downloads: SaveDownloads,
    download_cancelled: Arc<Mutex<BTreeSet<u32>>>,
    download_paused: Arc<Mutex<BTreeSet<u32>>>,
    sound: AudioOutput,
    audio_muted: Arc<AtomicBool>,
    audio_streams_active: Arc<AtomicUsize>,
    location: Rc<RefCell<Option<LocationFix>>>,
    session_view: SessionViewConfig,
    color_scheme_dark: Option<bool>,
    is_composing: Cell<bool>,
}

impl Engine {
    #[expect(
        clippy::too_many_arguments,
        reason = "matches the chromium::Engine::new startup signature"
    )]
    pub fn new(
        _launch: &LaunchContext<'_>,
        profile: &Path,
        _persistent: bool,
        log_file: &Path,
        downloads: Downloads,
        dvc_downloads: crate::dvc_transfer::DvcPushDownloadManager,
        save_downloads: SaveDownloads,
        permissions: Permissions,
        sound: AudioOutput,
        proxy: Option<Proxy>,
        pump: Arc<Pump>,
    ) -> anyhow::Result<Self> {
        init_crypto();
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(log_file);

        if let Some(proxy) = proxy {
            let rules = parse_chromium_proxy_rules(&proxy);
            sanderling::embed::net::proxy::set_chooser(Some(Arc::new(FixedProxyChooser { rules })));
        }

        let initial_size = PhysicalSize::new(1280, 720);
        let pace = Rc::new(HeadlessPace::new(FRAME_INTERVAL).context("failed to start Sanderling frame pacer")?);
        let context = Rc::new(
            SoftwareRenderingContext::new_with_refresh_driver(initial_size, pace)
                .map_err(|error| anyhow::anyhow!("failed to initialize Sanderling SoftwareRenderingContext: {error:?}"))?,
        );

        let audio_muted = Arc::new(AtomicBool::new(false));
        let audio_streams_active = Arc::new(AtomicUsize::new(0));
        let next_audio_id = Arc::new(AtomicU32::new(1));
        {
            let sound_out = sound.clone();
            let muted = Arc::clone(&audio_muted);
            let active = Arc::clone(&audio_streams_active);
            let next_id = Arc::clone(&next_audio_id);
            set_audio_output_factory(Some(Arc::new(move |rate| {
                let id = next_id.fetch_add(1, Ordering::Relaxed) as i32;
                Box::new(RdpAudioSink::new(
                    id,
                    rate,
                    sound_out.clone(),
                    Arc::clone(&muted),
                    Arc::clone(&active),
                ))
            })));
        }

        let download_cancelled = Arc::new(Mutex::new(BTreeSet::new()));
        let download_paused = Arc::new(Mutex::new(BTreeSet::new()));
        sanderling::embed::net::download::set_download_handler(Some(Arc::new(SanderlingDownloadBridge {
            downloads: downloads.clone(),
            dvc_downloads: dvc_downloads.clone(),
            next_id: AtomicU32::new(1),
            cancelled: Arc::clone(&download_cancelled),
            paused: Arc::clone(&download_paused),
            pump: Arc::clone(&pump),
        })));

        let waker = PumpWaker(Arc::clone(&pump));
        let servo = ServoBuilder::default()
            .opts(Opts {
                config_dir: Some(profile.to_path_buf()),
                // Single-process keeps embedded RDP server deployment self-contained without needing separate helper
                // bootstrapping; multiprocess can be opted into once the host runs as the standalone server binary.
                multiprocess: false,
                hard_fail: false,
                ..Opts::default()
            })
            .preferences(preferences(cfg!(feature = "sanderling")))
            .event_loop_waker(Box::new(waker))
            .build();

        let user_content = Rc::new(UserContentManager::new(&servo));
        let main_world = UserScriptWorld {
            name: MAIN_BRIDGE_WORLD_NAME.into(),
            prelude: Arc::default(),
            in_page: true,
        };
        user_content.add_script(Rc::new(
            UserScript::new(build_sanderling_main_bridge_script(), None).in_world(main_world),
        ));
        let cred_world = UserScriptWorld {
            name: CRED_WORLD_NAME.into(),
            prelude: Arc::default(),
            in_page: false,
        };
        user_content.add_script(Rc::new(
            UserScript::new(build_sanderling_cred_script(), None).in_world(cred_world),
        ));

        let events = Rc::new(RefCell::new(VecDeque::new()));
        let location = Rc::new(RefCell::new(None));
        let geolocation = Rc::new(RdpGeolocationDelegate {
            location: Rc::clone(&location),
            watches: Rc::new(RefCell::new(Vec::new())),
        });
        let clipboard = Rc::new(RdpClipboardDelegate {
            clipboard: crate::private_clipboard::InMemoryClipboard::new(),
            pump: Arc::clone(&pump),
        });

        let shared = Rc::new_cyclic(|this| SharedState {
            this: this.clone(),
            tabs: RefCell::new(BTreeMap::new()),
            webview_to_tab: RefCell::new(BTreeMap::new()),
            active_tab: Cell::new(None),
            events: Rc::clone(&events),
            buffers: Rc::new(RefCell::new(Vec::new())),
            permissions: Rc::new(permissions),
            site_permission_overrides: Rc::new(RefCell::new(BTreeMap::new())),
            client_browser_handoff: Rc::new(Cell::new(false)),
            file_pickers: RefCell::new(BTreeMap::new()),
            next_chooser_id: Cell::new(0),
            prompts: RefCell::new(BTreeMap::new()),
            next_prompt_id: Cell::new(0),
            context_menus: RefCell::new(BTreeMap::new()),
            next_menu_id: Cell::new(0),
            frame_ready: Cell::new(false),
            size: Cell::new((1280, 720)),
            generation: Cell::new(0),
            scale: Cell::new(1.0),
            pump: Arc::clone(&pump),
            leaving: RefCell::new(Vec::new()),
        });

        Ok(Self {
            servo,
            context,
            user_content,
            geolocation,
            clipboard,
            shared,
            downloads,
            dvc_downloads,
            save_downloads,
            download_cancelled,
            download_paused,
            sound,
            audio_muted,
            audio_streams_active,
            location,
            session_view: SessionViewConfig::default(),
            color_scheme_dark: None,
            is_composing: Cell::new(false),
        })
    }

    pub fn create(&mut self, tab: i32, url: &str, width: u16, height: u16, generation: u64) -> anyhow::Result<()> {
        let w = width.max(1);
        let h = height.max(1);
        self.shared.size.set((w, h));
        self.shared.generation.set(generation);
        let phys = PhysicalSize::new(u32::from(w), u32::from(h));
        if self.context.size() != phys {
            self.context.resize(phys);
        }
        let parsed = Url::parse(url)
            .or_else(|_| Url::parse("about:blank"))
            .context("invalid URL")?;
        let delegate = self
            .shared
            .this
            .upgrade()
            .context("Sanderling shared delegate unavailable")?;
        let webview = WebViewBuilder::new(&self.servo, self.context.clone())
            .url(parsed)
            .hidpi_scale_factor(Scale::new(self.shared.scale.get()))
            .user_content_manager(Rc::clone(&self.user_content))
            .clipboard_delegate(self.clipboard.clone())
            .geolocation_delegate(self.geolocation.clone())
            .delegate(delegate)
            .build();
        webview.resize(phys);
        if let Some(dark) = self.color_scheme_dark {
            webview.notify_theme_change(if dark { Theme::Dark } else { Theme::Light });
        }
        let wid = webview.id();
        self.shared.webview_to_tab.borrow_mut().insert(wid, tab);
        self.shared.tabs.borrow_mut().insert(
            tab,
            Tab {
                webview,
                url: url.to_owned(),
                title: String::new(),
                loading: true,
                history: vec![HistoryEntry {
                    title: url.to_owned(),
                    url: url.to_owned(),
                }],
                history_index: 0,
                zoom_percent: 100,
                muted: false,
                ssl: Some(ssl_info_for_url(url)),
                media: MediaState::default(),
                prev_bgra: Vec::new(),
                painted_generation: None,
                cred_doc: None,
                cred_waiting: None,
                cred_queue: VecDeque::new(),
                tooltip_id: None,
            },
        );
        self.activate(tab);
        Ok(())
    }

    pub fn activate(&self, active: i32) {
        self.shared.active_tab.set(Some(active));
        let mut tabs = self.shared.tabs.borrow_mut();
        for (&id, entry) in tabs.iter_mut() {
            if id == active {
                entry.webview.show();
                entry.webview.set_focused(true);
                entry.painted_generation = None;
                self.audio_muted.store(entry.muted, Ordering::Relaxed);
            } else {
                entry.webview.set_focused(false);
                entry.webview.hide();
            }
        }
        self.shared.frame_ready.set(true);
        self.shared.pump.schedule(0);
    }

    pub fn resize(&self, width: u16, height: u16, generation: u64) {
        let w = width.max(1);
        let h = height.max(1);
        self.shared.size.set((w, h));
        self.shared.generation.set(generation);
        let phys = PhysicalSize::new(u32::from(w), u32::from(h));
        self.context.resize(phys);
        for entry in self.shared.tabs.borrow_mut().values_mut() {
            entry.webview.resize(phys);
            entry.painted_generation = None;
        }
        self.shared.frame_ready.set(true);
        self.shared.pump.schedule(0);
    }

    pub fn close(&self, tab: i32) -> anyhow::Result<()> {
        self.dismiss_tab_context_menus(tab);
        if let Some(entry) = self.shared.tabs.borrow_mut().remove(&tab) {
            self.shared.webview_to_tab.borrow_mut().remove(&entry.webview.id());
            entry.webview.hide();
            self.shared.leaving.borrow_mut().push(entry.webview);
        }
        if self.shared.active_tab.get() == Some(tab) {
            self.shared.active_tab.set(None);
        }
        self.shared.emit(Event::Closed(tab));
        Ok(())
    }

    pub fn load_url(&self, tab: i32, url: &str) {
        if let Ok(parsed) = Url::parse(url)
            && let Some(entry) = self.shared.tabs.borrow().get(&tab)
        {
            entry.webview.load(parsed);
        }
    }

    pub fn go_back(&self, tab: i32) {
        if let Some(entry) = self.shared.tabs.borrow().get(&tab)
            && entry.webview.can_go_back()
        {
            entry.webview.go_back(1);
        }
    }

    pub fn go_forward(&self, tab: i32) {
        if let Some(entry) = self.shared.tabs.borrow().get(&tab)
            && entry.webview.can_go_forward()
        {
            entry.webview.go_forward(1);
        }
    }

    pub fn reload(&self, tab: i32) {
        if let Some(entry) = self.shared.tabs.borrow().get(&tab) {
            entry.webview.reload();
        }
    }

    pub fn reload_ignore_cache(&self, tab: i32) {
        self.reload(tab);
    }

    pub fn stop_load(&self, tab: i32) {
        if let Some(entry) = self.shared.tabs.borrow().get(&tab) {
            entry.webview.stop_loading();
        }
    }

    pub fn set_focus(&self, tab: i32, focused: bool) {
        if let Some(entry) = self.shared.tabs.borrow().get(&tab) {
            entry.webview.set_focused(focused);
        }
    }

    pub fn send_mouse_move(&self, tab: i32, x: i32, y: i32, leave: bool, _modifiers: InputModifiers) {
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return;
        };
        if leave {
            entry
                .webview
                .notify_input_event(InputEvent::MouseLeftViewport(MouseLeftViewportEvent::default()));
        } else {
            let pt = DevicePoint::new(x as f32, y as f32);
            entry
                .webview
                .notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(pt.into())));
        }
    }

    pub fn send_mouse_click(
        &self,
        tab: i32,
        x: i32,
        y: i32,
        button: MouseButtonKind,
        pressed: bool,
        _modifiers: InputModifiers,
    ) {
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return;
        };
        let pt = DevicePoint::new(x as f32, y as f32);
        let btn = match button {
            MouseButtonKind::Left => MouseButton::Primary,
            MouseButtonKind::Middle => MouseButton::Auxiliary,
            MouseButtonKind::Right => MouseButton::Secondary,
        };
        let action = if pressed {
            MouseButtonAction::Down
        } else {
            MouseButtonAction::Up
        };
        entry
            .webview
            .notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(action, btn, pt.into())));
    }

    pub fn send_mouse_wheel(&self, tab: i32, x: i32, y: i32, delta_x: i32, delta_y: i32, modifiers: InputModifiers) {
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return;
        };
        let pt = DevicePoint::new(x as f32, y as f32);
        let delta = WheelDelta {
            x: f64::from(delta_x),
            y: f64::from(delta_y),
            z: 0.0,
            mode: WheelMode::DeltaPixel,
        };
        entry.webview.notify_input_event(InputEvent::Wheel(WheelEvent::new(
            delta,
            pt.into(),
            servo_modifiers(modifiers),
        )));
    }

    pub fn send_unicode_char(&self, tab: i32, unit: u16, modifiers: InputModifiers) {
        let Some(ch) = char::from_u32(u32::from(unit)) else {
            return;
        };
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return;
        };
        let key = Key::Character(ch.to_string());
        let mods = servo_modifiers(modifiers);
        let down = KeyboardEvent::new_without_event(
            KeyState::Down,
            key.clone(),
            Code::Unidentified,
            Location::Standard,
            mods,
            false,
            false,
        );
        let up = KeyboardEvent::new_without_event(
            KeyState::Up,
            key,
            Code::Unidentified,
            Location::Standard,
            mods,
            false,
            false,
        );
        entry.webview.notify_input_event(InputEvent::Keyboard(down));
        entry.webview.notify_input_event(InputEvent::Keyboard(up));
    }

    pub fn send_key_down(&self, tab: i32, key: &KeyInput) {
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return;
        };
        let ev = servo_keyboard_event(&key.down, key.scancode, key.altgr, key.modifiers, KeyState::Down);
        entry.webview.notify_input_event(InputEvent::Keyboard(ev));
    }

    pub fn send_key_up(&self, tab: i32, key: &KeyInput, _system_key: bool, modifiers: InputModifiers) {
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return;
        };
        let ev = servo_keyboard_event(&key.down, key.scancode, key.altgr, modifiers, KeyState::Up);
        entry.webview.notify_input_event(InputEvent::Keyboard(ev));
    }

    pub fn send_touch(&self, tab: i32, touch: &TouchInput) {
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return;
        };
        let event_type = match touch.phase {
            TouchPhase::Pressed => TouchEventType::Down,
            TouchPhase::Moved => TouchEventType::Move,
            TouchPhase::Released => TouchEventType::Up,
            TouchPhase::Cancelled => TouchEventType::Cancel,
        };
        let pointer_type = match touch.pointer {
            PointerKind::Touch => TouchPointerType::Touch,
            PointerKind::Pen | PointerKind::Eraser => TouchPointerType::Pen,
        };
        let ev = TouchEvent::new(
            event_type,
            TouchId(touch.id),
            DevicePoint::new(touch.x, touch.y).into(),
            pointer_type,
        );
        entry.webview.notify_input_event(InputEvent::Touch(ev));
    }

    pub fn finish_file_chooser(&self, id: u64, paths: Option<&[PathBuf]>) {
        let Some(mut picker) = self.shared.file_pickers.borrow_mut().remove(&id) else {
            return;
        };
        match paths {
            Some(paths) => {
                picker.select(paths);
                picker.submit();
            }
            None => picker.dismiss(),
        }
    }

    pub fn finish_prompt(&self, id: u64, answer: &crate::prompt::Answer) {
        let Some(prompt) = self.shared.prompts.borrow_mut().remove(&id) else {
            return;
        };
        match prompt {
            OpenPrompt::Dialog(dialog) => match (dialog, answer) {
                (SimpleDialog::Alert(a), _) => a.confirm(),
                (SimpleDialog::Confirm(c), crate::prompt::Answer::Allow(_)) => c.confirm(),
                (SimpleDialog::Confirm(c), _) => c.dismiss(),
                (SimpleDialog::Prompt(mut p), crate::prompt::Answer::Allow(text)) => {
                    if let Some(text) = text {
                        p.set_current_value(text);
                    }
                    p.confirm();
                }
                (SimpleDialog::Prompt(p), _) => p.dismiss(),
            },
            OpenPrompt::Permission {
                tab,
                request,
                origin,
                feature,
            } => match answer {
                crate::prompt::Answer::Allow(_) => {
                    request.allow();
                    let resource = match feature {
                        PermissionFeature::Geolocation => Some(now_browser_pdu::NowBrowserIndicators::LOCATION),
                        PermissionFeature::Camera => Some(now_browser_pdu::NowBrowserIndicators::CAMERA),
                        PermissionFeature::Microphone => Some(now_browser_pdu::NowBrowserIndicators::MICROPHONE),
                        _ => None,
                    };
                    if let Some(resource) = resource {
                        self.shared.emit(Event::ResourceUsed { tab, origin, resource });
                    }
                }
                _ => request.deny(),
            },
            OpenPrompt::Auth(request) => {
                if let crate::prompt::Answer::Credentials { username, password } = answer {
                    request.authenticate(username.clone(), password.clone());
                }
            }
        }
    }

    pub fn forget_prompt(&self, id: u64) {
        self.shared.prompts.borrow_mut().remove(&id);
    }

    pub fn finish_context_menu(&self, id: u64, command_id: Option<i32>) {
        let Some(entry) = self.shared.context_menus.borrow_mut().remove(&id) else {
            return;
        };
        let Some(cmd) = command_id else {
            entry.menu.dismiss();
            return;
        };
        match cmd {
            MENU_OPEN_LINK_NEW_TAB => {
                entry.menu.dismiss();
                if let Some(url) = entry.link_url {
                    self.shared.emit(Event::Open(url));
                }
            }
            MENU_OPEN_LINK_LOCAL_BROWSER => {
                entry.menu.dismiss();
                if let Some(url) = entry.link_url {
                    self.shared.emit(Event::OpenInClientBrowser { tab: entry.tab, url });
                }
            }
            MENU_COPY_LINK => {
                entry.menu.dismiss();
                if let Some(url) = entry.link_url {
                    self.shared.emit(Event::CopyText(url));
                }
            }
            MENU_OPEN_IMAGE_NEW_TAB => {
                entry.menu.dismiss();
                if let Some(url) = entry.image_url {
                    self.shared.emit(Event::Open(url));
                }
            }
            MENU_COPY_IMAGE_URL => {
                entry.menu.dismiss();
                if let Some(url) = entry.image_url {
                    self.shared.emit(Event::CopyText(url));
                }
            }
            MENU_PRINT => {
                entry.menu.dismiss();
                self.shared.emit(Event::PrintTab(entry.tab));
            }
            other => {
                if let Some(&action) = entry.actions.get(&other) {
                    entry.menu.select(action);
                } else {
                    entry.menu.dismiss();
                }
            }
        }
    }

    pub fn dismiss_tab_context_menus(&self, tab: i32) {
        let ids: Vec<u64> = self
            .shared
            .context_menus
            .borrow()
            .iter()
            .filter(|(_, m)| m.tab == tab)
            .map(|(&id, _)| id)
            .collect();
        for id in ids {
            self.finish_context_menu(id, None);
        }
    }

    pub fn dismiss_all_context_menus(&self) {
        let ids: Vec<u64> = self.shared.context_menus.borrow().keys().copied().collect();
        for id in ids {
            self.finish_context_menu(id, None);
        }
    }

    pub fn cancel_downloads(&self) {
        self.downloads.cancel_all();
    }

    pub fn cancel_download(&self, id: u32) {
        self.download_cancelled.lock().expect("cancelled lock").insert(id);
        self.downloads.cancel(id);
        self.dvc_downloads.cancel(id);
    }

    pub fn listed_downloads(&self) -> Vec<crate::download::Listed> {
        self.downloads.listed()
    }

    pub fn find(&self, tab: i32, text: &str, forward: bool, _match_case: bool, next: bool) {
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return;
        };
        let words = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned());
        let action = if !next {
            "new"
        } else if forward {
            "next"
        } else {
            "previous"
        };
        let events = Rc::clone(&self.shared.events);
        let pump = Arc::clone(&self.shared.pump);
        entry
            .webview
            .evaluate_javascript(format!("({FIND_SCRIPT})({words}, '{action}')"), move |result| {
                let (active, matches) = match result {
                    Ok(JSValue::Array(items)) => match items.as_slice() {
                        [JSValue::Number(cur), JSValue::Number(cnt)] => (*cur as u32, *cnt as u32),
                        _ => (0, 0),
                    },
                    _ => (0, 0),
                };
                push_event(
                    &events,
                    Event::Found(
                        tab,
                        Found {
                            matches,
                            active,
                            rect: now_browser_pdu::NowBrowserRect::default(),
                            last: true,
                        },
                    ),
                );
                pump.schedule(0);
            });
    }

    pub fn stop_finding(&self, tab: i32, _clear: bool) {
        if let Some(entry) = self.shared.tabs.borrow().get(&tab) {
            entry
                .webview
                .evaluate_javascript(format!("({FIND_SCRIPT})('', 'close')"), |_| {});
        }
    }

    pub fn go_to_history(&mut self, tab: i32, offset: i32) -> anyhow::Result<()> {
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            anyhow::bail!("unknown browser tab");
        };
        if offset < 0 {
            entry.webview.go_back(offset.unsigned_abs() as usize);
        } else if offset > 0 {
            entry.webview.go_forward(offset as usize);
        }
        Ok(())
    }

    pub fn history(&self, tab: i32) -> Option<(usize, Vec<HistoryEntry>)> {
        let tabs = self.shared.tabs.borrow();
        let entry = tabs.get(&tab)?;
        Some((entry.history_index, entry.history.clone()))
    }

    pub fn downloads_available(&self) -> bool {
        self.downloads.available().is_ok()
    }

    pub fn pause_download(&self, id: u32, pause: bool) {
        let mut paused = self.download_paused.lock().expect("paused lock");
        if pause {
            paused.insert(id);
        } else {
            paused.remove(&id);
        }
    }

    pub fn download_paused(&self, id: u32) -> bool {
        self.download_paused.lock().expect("paused lock").contains(&id)
    }

    pub fn cancel_save_download(&self, id: u32) {
        self.save_downloads.ids.borrow_mut().remove(&id);
        self.cancel_download(id);
    }

    pub fn chooser_id(&self) -> u64 {
        self.shared.next_chooser_id()
    }

    fn capture_tab_rgba(&self, tab: i32) -> Option<sanderling::embed::image::RgbaImage> {
        let tabs = self.shared.tabs.borrow();
        let entry = tabs.get(&tab)?;
        if self.context.make_current().is_err() {
            return None;
        }
        self.context.prepare_for_rendering();
        entry.webview.paint();
        let size = self.context.size();
        let rect = DeviceIntRect::from_origin_and_size(
            DeviceIntPoint::zero(),
            DeviceIntSize::new(size.width as i32, size.height as i32),
        );
        self.context.read_to_image(rect)
    }

    pub fn print_to_pdf(&self, tab: i32, title: &str) -> anyhow::Result<()> {
        let rgba = self
            .capture_tab_rgba(tab)
            .context("could not capture Sanderling tab for PDF export")?;
        let (download_id, path, via_dvc) = if self.downloads.available().is_ok() {
            let (id, path) = self.downloads.begin_print(title)?;
            (id, path, false)
        } else if self.dvc_downloads.available() {
            let (id, path) = self.dvc_downloads.begin_print(title)?;
            (id, path, true)
        } else {
            anyhow::bail!("no download channel available for Print to PDF");
        };
        let mut file = File::create(&path).with_context(|| format!("failed to create PDF {}", path.display()))?;
        write_rgba_pages_pdf(&[rgba], title, &mut file)?;
        file.sync_all()?;
        let len = file.metadata()?.len();
        if via_dvc {
            let _ = self
                .dvc_downloads
                .on_cef_progress(download_id, len, Some(len), false, true, false);
        } else {
            self.downloads.set_total(download_id, Some(len));
            self.downloads.progress(download_id, len, true, false);
        }
        Ok(())
    }

    pub fn print_for_printer(
        &self,
        tab: i32,
        path: PathBuf,
        device: Option<u32>,
        title: String,
    ) -> anyhow::Result<()> {
        let ok = if let Some(rgba) = self.capture_tab_rgba(tab) {
            File::create(&path)
                .and_then(|mut f| write_rgba_pages_pdf(&[rgba], &title, &mut f))
                .is_ok()
        } else {
            false
        };
        self.shared.emit(Event::PrinterPdf {
            device,
            title,
            path,
            ok,
        });
        Ok(())
    }

    pub fn set_location(&mut self, location: Option<LocationFix>) -> anyhow::Result<()> {
        *self.location.borrow_mut() = location;
        self.geolocation.push_update(location.as_ref());
        Ok(())
    }

    pub fn set_session_view(&mut self, view: SessionViewConfig) -> anyhow::Result<()> {
        self.session_view = view;
        let scale = self.session_view.scale() as f32;
        self.shared.scale.set(scale);
        for entry in self.shared.tabs.borrow().values() {
            entry.webview.set_hidpi_scale_factor(Scale::new(scale));
        }
        Ok(())
    }

    pub fn set_client_browser_handoff(&self, enabled: bool) {
        self.shared.client_browser_handoff.set(enabled);
    }

    pub fn site_permissions(&self, origin_filter: &str) -> Vec<now_browser_pdu::NowBrowserSitePermissionEntry> {
        use now_browser_pdu::{
            NowBrowserOrigin, NowBrowserPermission, NowBrowserSitePermissionEntry, NowBrowserSitePermissionFlags,
            NowBrowserSitePermissionSetting,
        };

        let label = |perm: NowBrowserPermission| match perm {
            NowBrowserPermission::CAMERA => "Camera",
            NowBrowserPermission::MICROPHONE => "Microphone",
            NowBrowserPermission::LOCATION => "Location",
            NowBrowserPermission::NOTIFICATIONS => "Notifications",
            NowBrowserPermission::AUTOMATIC_DOWNLOADS => "Automatic downloads",
            NowBrowserPermission::STORAGE_ACCESS => "Storage access",
            _ => "Permission",
        };
        let overrides = self.shared.site_permission_overrides.borrow();
        let mut origins = BTreeSet::new();
        if !origin_filter.is_empty() {
            if let Some(canonical) = crate::origin::OriginPolicy::canonicalize(origin_filter) {
                origins.insert(canonical);
            }
        } else {
            for allowed in self
                .shared
                .permissions
                .media
                .origins()
                .iter()
                .chain(self.shared.permissions.location.origins())
            {
                if let crate::origin::AllowedOrigin::Origin(origin) = allowed {
                    origins.insert(origin.clone());
                }
            }
            for (origin, _) in overrides.keys() {
                origins.insert(origin.clone());
            }
        }

        let mut entries = Vec::new();
        for origin in origins {
            let origin_pdu = NowBrowserOrigin::new(origin.as_str(), crate::prompt::display_origin(&origin));
            let mut emitted = BTreeSet::new();
            if self.shared.permissions.media.allows(&origin) {
                for perm in [NowBrowserPermission::CAMERA, NowBrowserPermission::MICROPHONE] {
                    emitted.insert(perm.0);
                    entries.push(NowBrowserSitePermissionEntry::new(
                        origin_pdu.clone(),
                        perm,
                        NowBrowserSitePermissionSetting::ALLOW,
                        NowBrowserSitePermissionFlags::POLICY,
                        label(perm),
                    ));
                }
            }
            if self.shared.permissions.location.allows(&origin) {
                let perm = NowBrowserPermission::LOCATION;
                emitted.insert(perm.0);
                entries.push(NowBrowserSitePermissionEntry::new(
                    origin_pdu.clone(),
                    perm,
                    NowBrowserSitePermissionSetting::ALLOW,
                    NowBrowserSitePermissionFlags::POLICY,
                    label(perm),
                ));
            }
            for ((ov_origin, perm_code), setting) in overrides.iter() {
                if *ov_origin == origin && !emitted.contains(perm_code) {
                    let perm = NowBrowserPermission(*perm_code);
                    entries.push(NowBrowserSitePermissionEntry::new(
                        origin_pdu.clone(),
                        perm,
                        *setting,
                        NowBrowserSitePermissionFlags::empty(),
                        label(perm),
                    ));
                }
            }
        }
        entries
    }

    pub fn set_site_permission(&self, update: &now_browser_pdu::NowBrowserSitePermissionSetMsg) -> bool {
        use now_browser_pdu::{NowBrowserPermission, NowBrowserSitePermissionSetting};

        let Some(canonical) = crate::origin::OriginPolicy::canonicalize(&update.origin) else {
            return false;
        };
        let perm = update.permission;
        match perm {
            NowBrowserPermission::CAMERA | NowBrowserPermission::MICROPHONE => {
                if self.shared.permissions.media.allows(&canonical) || !self.shared.permissions.prompt_media {
                    return false;
                }
            }
            NowBrowserPermission::LOCATION => {
                if self.shared.permissions.location.allows(&canonical) || !self.shared.permissions.prompt_location {
                    return false;
                }
            }
            NowBrowserPermission::NOTIFICATIONS
            | NowBrowserPermission::AUTOMATIC_DOWNLOADS
            | NowBrowserPermission::STORAGE_ACCESS => {}
            _ => return false,
        }
        let mut overrides = self.shared.site_permission_overrides.borrow_mut();
        match update.setting {
            NowBrowserSitePermissionSetting::ASK => overrides.remove(&(canonical, perm.0)).is_some(),
            NowBrowserSitePermissionSetting::ALLOW | NowBrowserSitePermissionSetting::BLOCK => {
                overrides.insert((canonical, perm.0), update.setting) != Some(update.setting)
            }
            _ => false,
        }
    }

    pub fn set_color_scheme(&mut self, dark: Option<bool>) {
        self.color_scheme_dark = dark;
        let theme = if dark.unwrap_or(false) {
            Theme::Dark
        } else {
            Theme::Light
        };
        for entry in self.shared.tabs.borrow().values() {
            entry.webview.notify_theme_change(theme);
        }
    }

    pub fn set_reduced_motion(&mut self, _reduce: Option<bool>) {}

    pub fn set_contrast(&mut self, _contrast: Option<now_browser_pdu::NowBrowserContrast>) {}

    pub fn set_accept_languages(&mut self, _languages: Option<&str>) {}

    pub fn eval_js(&self, tab: i32, expression: &str) {
        if let Some(entry) = self.shared.tabs.borrow().get(&tab) {
            entry.webview.evaluate_javascript(expression.to_owned(), |_| {});
        }
    }

    pub fn eval_cred_js(&self, tab: i32, expression: &str) {
        // Extract the JSON array passed to `__nowBrowserCredFill([...])` and dispatch it strictly into the isolated
        // `now_browser_cred` world via the pending `__sanderlingHost` command channel.
        let Some(start) = expression.find("__nowBrowserCredFill(") else {
            return;
        };
        let rest = &expression[start + "__nowBrowserCredFill(".len()..];
        let Some(end) = rest.rfind(");") else {
            return;
        };
        let pairs_json = rest[..end].to_owned();
        let mut tabs = self.shared.tabs.borrow_mut();
        if let Some(entry) = tabs.get_mut(&tab) {
            if let Some(waiting) = entry.cred_waiting.take() {
                waiting.success(pairs_json);
            } else if entry.cred_queue.len() < 16 {
                entry.cred_queue.push_back(pairs_json);
            }
        }
    }

    pub fn set_idle_override(&self, _is_user_active: bool, _is_screen_unlocked: bool) {}

    pub fn ime_commit_text(&self, tab: i32, text: &str) {
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return;
        };
        let ev = if self.is_composing.replace(false) {
            ImeEvent::Composition(CompositionEvent {
                state: CompositionState::End,
                data: text.to_owned(),
            })
        } else {
            ImeEvent::Commit(text.to_owned())
        };
        entry.webview.notify_input_event(InputEvent::Ime(ev));
    }

    pub fn ime_set_composition(
        &self,
        tab: i32,
        text: &str,
        _cursor: u32,
        _spans: &[now_browser_pdu::NowBrowserCompositionSpan],
        cancel: bool,
    ) {
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return;
        };
        if cancel || text.is_empty() {
            if self.is_composing.replace(false) {
                entry.webview.notify_input_event(InputEvent::Ime(ImeEvent::Composition(
                    CompositionEvent {
                        state: CompositionState::End,
                        data: String::new(),
                    },
                )));
            }
            return;
        }
        if !self.is_composing.replace(true) {
            entry.webview.notify_input_event(InputEvent::Ime(ImeEvent::Composition(
                CompositionEvent {
                    state: CompositionState::Start,
                    data: String::new(),
                },
            )));
        }
        entry.webview.notify_input_event(InputEvent::Ime(ImeEvent::Composition(
            CompositionEvent {
                state: CompositionState::Update,
                data: text.to_owned(),
            },
        )));
    }

    pub fn reset_session_overrides(&mut self) -> anyhow::Result<()> {
        *self.location.borrow_mut() = None;
        self.geolocation.push_update(None);
        self.color_scheme_dark = None;
        self.shared.site_permission_overrides.borrow_mut().clear();
        Ok(())
    }

    pub fn adjust_zoom(&self, tab: i32, delta: i8) {
        let mut tabs = self.shared.tabs.borrow_mut();
        let Some(entry) = tabs.get_mut(&tab) else {
            return;
        };
        let next_percent = if delta == 0 {
            100
        } else {
            let level = (zoom_level(entry.zoom_percent) + f64::from(delta) * 0.5).clamp(-5.0, 5.0);
            zoom_percent(level)
        };
        entry.zoom_percent = next_percent;
        entry.webview.set_page_zoom(next_percent as f32 / 100.0);
    }

    pub fn refresh_tab_zoom(&self, _tab: i32) {}

    pub fn note_url(&self, tab: i32, url: &str) {
        if let Some(entry) = self.shared.tabs.borrow_mut().get_mut(&tab) {
            entry.url = url.to_owned();
            entry.ssl = Some(ssl_info_for_url(url));
        }
    }

    pub fn set_zoom_percent(&self, tab: i32, percent: u32) {
        let clamped = if percent == 0 { 100 } else { percent.clamp(25, 500) };
        if let Some(entry) = self.shared.tabs.borrow_mut().get_mut(&tab) {
            entry.zoom_percent = clamped;
            entry.webview.set_page_zoom(clamped as f32 / 100.0);
        }
    }

    pub fn set_muted(&self, tab: i32, muted: bool) {
        if let Some(entry) = self.shared.tabs.borrow_mut().get_mut(&tab) {
            entry.muted = muted;
        }
        if self.shared.active_tab.get() == Some(tab) {
            self.audio_muted.store(muted, Ordering::Relaxed);
        }
    }

    pub fn exit_fullscreen(&self, tab: i32) {
        if let Some(entry) = self.shared.tabs.borrow().get(&tab) {
            entry.webview.exit_fullscreen();
        }
    }

    pub fn edit(&self, tab: i32, edit: Edit) {
        let cmd = match edit {
            Edit::Undo => "undo",
            Edit::Redo => "redo",
            Edit::Cut => "cut",
            Edit::Copy => "copy",
            Edit::Paste | Edit::PastePlain => "paste",
            Edit::SelectAll => "selectAll",
            Edit::Delete => "delete",
        };
        self.eval_js(tab, &format!("document.execCommand('{cmd}');"));
    }

    pub fn tab_info(&self, tab: i32) -> TabInfo {
        let tabs = self.shared.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return TabInfo::default();
        };
        let audible = self.sound.is_enabled()
            && self.shared.active_tab.get() == Some(tab)
            && self.audio_streams_active.load(Ordering::Relaxed) > 0
            && !entry.muted;
        TabInfo {
            zoom_percent: entry.zoom_percent,
            audible,
            muted: entry.muted,
            ssl: entry.ssl.clone(),
        }
    }

    pub fn refresh_security(&self, tab: i32) {
        if let Some(entry) = self.shared.tabs.borrow_mut().get_mut(&tab) {
            entry.ssl = Some(ssl_info_for_url(&entry.url));
        }
    }

    pub fn download_status(&self) -> String {
        self.downloads.status()
    }

    pub fn browser_id(&self, tab: i32) -> Option<i32> {
        self.shared.tabs.borrow().contains_key(&tab).then_some(tab)
    }

    pub fn uses_cef_runtime(&self) -> bool {
        false
    }

    pub fn in_memory_clipboard(&self) -> Option<crate::private_clipboard::InMemoryClipboard> {
        Some(self.clipboard.clipboard.clone())
    }

    pub fn recycle(&self, mut buffer: Vec<u8>) {
        buffer.clear();
        let mut buffers = self.shared.buffers.borrow_mut();
        if buffers.len() < 4 {
            buffers.push(buffer);
        }
    }

    fn paint_active_if_ready(&mut self) {
        if !self.shared.frame_ready.take() {
            return;
        }
        let Some(tab) = self.shared.active_tab.get() else {
            return;
        };
        let (width, height) = self.shared.size.get();
        let generation = self.shared.generation.get();
        let mut tabs = self.shared.tabs.borrow_mut();
        let Some(entry) = tabs.get_mut(&tab) else {
            return;
        };
        if self.context.make_current().is_err() {
            return;
        }
        self.context.prepare_for_rendering();
        entry.webview.paint();
        let phys = self.context.size();
        let rw = phys.width.min(u32::from(width));
        let rh = phys.height.min(u32::from(height));
        if rw == 0 || rh == 0 {
            return;
        }
        let rect = DeviceIntRect::from_origin_and_size(
            DeviceIntPoint::zero(),
            DeviceIntSize::new(rw as i32, rh as i32),
        );
        let Some(img) = self.context.read_to_image(rect) else {
            return;
        };
        let full_len = (rw as usize) * (rh as usize) * 4;
        let force_full = entry.painted_generation != Some((generation, width, height))
            || entry.prev_bgra.len() != full_len;

        let mut full_bgra = self.shared.buffers.borrow_mut().pop().unwrap_or_default();
        full_bgra.clear();
        full_bgra.reserve(full_len);
        for px in img.as_raw().as_chunks::<4>().0 {
            full_bgra.push(px[2]);
            full_bgra.push(px[1]);
            full_bgra.push(px[0]);
            full_bgra.push(px[3]);
        }

        let (rects, pixels) = if force_full {
            entry.prev_bgra.clear();
            entry.prev_bgra.extend_from_slice(&full_bgra);
            entry.painted_generation = Some((generation, width, height));
            (
                vec![crate::damage::Rect {
                    x: 0,
                    y: 0,
                    width: rw,
                    height: rh,
                }],
                full_bgra,
            )
        } else if let Some(dirty) = diff_bgra_bounds(&entry.prev_bgra, &full_bgra, rw as usize, rh as usize) {
            let mut sub = Vec::with_capacity((dirty.width as usize) * (dirty.height as usize) * 4);
            let stride = (rw as usize) * 4;
            for row in dirty.y..dirty.y + dirty.height {
                let start = (row as usize) * stride + (dirty.x as usize) * 4;
                let end = start + (dirty.width as usize) * 4;
                sub.extend_from_slice(&full_bgra[start..end]);
                entry.prev_bgra[start..end].copy_from_slice(&full_bgra[start..end]);
            }
            self.recycle(full_bgra);
            (vec![dirty], sub)
        } else {
            self.recycle(full_bgra);
            return;
        };

        crate::stats::paint(rects.iter().map(|r| u64::from(r.width) * u64::from(r.height)).sum());
        push_event(
            &self.shared.events,
            Event::Paint {
                tab,
                popup: false,
                generation,
                width: rw as u16,
                height: rh as u16,
                rects,
                pixels,
            },
        );
    }

    pub fn poll(&mut self) -> anyhow::Result<Vec<Event>> {
        self.servo.spin_event_loop();
        self.shared.leaving.borrow_mut().clear();
        self.paint_active_if_ready();
        let drained: Vec<Event> = self.shared.events.borrow_mut().drain(..).collect();
        Ok(drained)
    }

    pub fn shutdown(self) -> anyhow::Result<()> {
        set_audio_output_factory(None);
        sanderling::embed::net::download::set_download_handler(None);
        sanderling::embed::net::proxy::set_chooser(None);
        self.shared.tabs.borrow_mut().clear();
        self.shared.leaving.borrow_mut().clear();
        let _ = (&self.sound, self.save_downloads.limit);
        Ok(())
    }
}

/// Computes the minimal bounding [`crate::damage::Rect`] of pixels that differ between two top-down BGRA frames.
fn diff_bgra_bounds(prev: &[u8], curr: &[u8], width: usize, height: usize) -> Option<crate::damage::Rect> {
    let stride = width.checked_mul(4)?;
    if prev.len() != stride.checked_mul(height)? || curr.len() != prev.len() {
        return None;
    }
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for y in 0..height {
        let row_start = y * stride;
        let row_end = row_start + stride;
        if prev[row_start..row_end] == curr[row_start..row_end] {
            continue;
        }
        min_y = min_y.min(y);
        max_y = max_y.max(y + 1);
        for x in 0..width {
            let off = row_start + x * 4;
            if prev[off..off + 4] != curr[off..off + 4] {
                min_x = min_x.min(x);
                max_x = max_x.max(x + 1);
            }
        }
    }
    if min_x < max_x && min_y < max_y {
        Some(crate::damage::Rect {
            x: min_x as u32,
            y: min_y as u32,
            width: (max_x - min_x) as u32,
            height: (max_y - min_y) as u32,
        })
    } else {
        None
    }
}

fn servo_modifiers(modifiers: InputModifiers) -> Modifiers {
    let mut result = Modifiers::empty();
    result.set(Modifiers::SHIFT, modifiers.shift);
    result.set(Modifiers::CONTROL, modifiers.ctrl || modifiers.alt_graph);
    result.set(Modifiers::ALT, modifiers.alt || modifiers.alt_graph);
    result.set(Modifiers::META, modifiers.meta);
    result.set(Modifiers::ALT_GRAPH, modifiers.alt_graph);
    result.set(Modifiers::CAPS_LOCK, modifiers.caps_lock);
    result.set(Modifiers::NUM_LOCK, modifiers.num_lock);
    result
}

fn servo_keyboard_event(
    down: &KeyDown,
    scancode: Scancode,
    altgr: bool,
    modifiers: InputModifiers,
    state: KeyState,
) -> KeyboardEvent {
    let key = servo_key(down, altgr);
    let code = servo_code(scancode);
    let location = match down.location {
        KeyLocation::Standard => Location::Standard,
        KeyLocation::Left => Location::Left,
        KeyLocation::Right => Location::Right,
        KeyLocation::Numpad => Location::Numpad,
    };
    KeyboardEvent::new_without_event(
        state,
        key,
        code,
        location,
        servo_modifiers(modifiers),
        down.repeat,
        false,
    )
}

fn servo_key(down: &KeyDown, altgr: bool) -> Key {
    if down.virtual_key == 0x12 && altgr && down.location == KeyLocation::Right {
        return Key::Named(NamedKey::AltGraph);
    }
    if let Some(named) = servo_named_key(down.virtual_key) {
        return Key::Named(named);
    }
    match down.key {
        KeyValue::Dead(_) => Key::Named(NamedKey::Dead),
        KeyValue::Text(text) => {
            let s: String = text.chars().collect();
            if s.is_empty() {
                Key::Named(NamedKey::Unidentified)
            } else {
                Key::Character(s)
            }
        }
        KeyValue::None => Key::Named(NamedKey::Unidentified),
    }
}

fn servo_named_key(vk: u8) -> Option<NamedKey> {
    Some(match vk {
        0x08 => NamedKey::Backspace,
        0x09 => NamedKey::Tab,
        0x0C => NamedKey::Clear,
        0x0D => NamedKey::Enter,
        0x10 => NamedKey::Shift,
        0x11 => NamedKey::Control,
        0x12 => NamedKey::Alt,
        0x13 => NamedKey::Pause,
        0x14 => NamedKey::CapsLock,
        0x1B => NamedKey::Escape,
        0x21 => NamedKey::PageUp,
        0x22 => NamedKey::PageDown,
        0x23 => NamedKey::End,
        0x24 => NamedKey::Home,
        0x25 => NamedKey::ArrowLeft,
        0x26 => NamedKey::ArrowUp,
        0x27 => NamedKey::ArrowRight,
        0x28 => NamedKey::ArrowDown,
        0x2C => NamedKey::PrintScreen,
        0x2D => NamedKey::Insert,
        0x2E => NamedKey::Delete,
        0x2F => NamedKey::Help,
        0x5B | 0x5C => NamedKey::Meta,
        0x5D => NamedKey::ContextMenu,
        0x70 => NamedKey::F1,
        0x71 => NamedKey::F2,
        0x72 => NamedKey::F3,
        0x73 => NamedKey::F4,
        0x74 => NamedKey::F5,
        0x75 => NamedKey::F6,
        0x76 => NamedKey::F7,
        0x77 => NamedKey::F8,
        0x78 => NamedKey::F9,
        0x79 => NamedKey::F10,
        0x7A => NamedKey::F11,
        0x7B => NamedKey::F12,
        0x90 => NamedKey::NumLock,
        0x91 => NamedKey::ScrollLock,
        _ => return None,
    })
}

fn servo_code(scancode: Scancode) -> Code {
    match scancode.usb_usage() {
        Some(0x07_0004) => Code::KeyA,
        Some(0x07_0005) => Code::KeyB,
        Some(0x07_0006) => Code::KeyC,
        Some(0x07_0007) => Code::KeyD,
        Some(0x07_0008) => Code::KeyE,
        Some(0x07_0009) => Code::KeyF,
        Some(0x07_000A) => Code::KeyG,
        Some(0x07_000B) => Code::KeyH,
        Some(0x07_000C) => Code::KeyI,
        Some(0x07_000D) => Code::KeyJ,
        Some(0x07_000E) => Code::KeyK,
        Some(0x07_000F) => Code::KeyL,
        Some(0x07_0010) => Code::KeyM,
        Some(0x07_0011) => Code::KeyN,
        Some(0x07_0012) => Code::KeyO,
        Some(0x07_0013) => Code::KeyP,
        Some(0x07_0014) => Code::KeyQ,
        Some(0x07_0015) => Code::KeyR,
        Some(0x07_0016) => Code::KeyS,
        Some(0x07_0017) => Code::KeyT,
        Some(0x07_0018) => Code::KeyU,
        Some(0x07_0019) => Code::KeyV,
        Some(0x07_001A) => Code::KeyW,
        Some(0x07_001B) => Code::KeyX,
        Some(0x07_001C) => Code::KeyY,
        Some(0x07_001D) => Code::KeyZ,
        Some(0x07_0028) => Code::Enter,
        Some(0x07_0029) => Code::Escape,
        Some(0x07_002A) => Code::Backspace,
        Some(0x07_002B) => Code::Tab,
        Some(0x07_002C) => Code::Space,
        Some(0x07_004F) => Code::ArrowRight,
        Some(0x07_0050) => Code::ArrowLeft,
        Some(0x07_0051) => Code::ArrowDown,
        Some(0x07_0052) => Code::ArrowUp,
        _ => Code::Unidentified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_bgra_bounds_finds_minimal_changed_region() {
        let prev = vec![0u8; 4 * 4 * 4];
        let mut curr = prev.clone();
        // Mutate pixel (2, 1) and (3, 2)
        curr[(4 + 2) * 4] = 255;
        curr[(2 * 4 + 3) * 4 + 1] = 128;
        let rect = diff_bgra_bounds(&prev, &curr, 4, 4).expect("dirty rect");
        assert_eq!(
            rect,
            crate::damage::Rect {
                x: 2,
                y: 1,
                width: 2,
                height: 2,
            }
        );
        assert!(diff_bgra_bounds(&prev, &prev, 4, 4).is_none());
    }

    #[test]
    fn parses_chromium_proxy_rules_and_bypass_list() {
        use sanderling::embed::net::proxy::Route;

        let rules = parse_chromium_proxy_rules(&Proxy {
            server: "http=proxy-a:3128;https=proxy-b:8443".to_owned(),
            bypass_list: Some("localhost;*.internal.example".to_owned()),
        });
        let http_route = rules.routes(&Url::parse("http://example.com/").unwrap());
        assert!(matches!(&http_route[0], Route::Through(s) if s.host == "proxy-a" && s.port == 3128));
        let https_route = rules.routes(&Url::parse("https://example.com/").unwrap());
        assert!(matches!(&https_route[0], Route::Through(s) if s.host == "proxy-b" && s.port == 8443));
        let bypassed = rules.routes(&Url::parse("https://app.internal.example/").unwrap());
        assert_eq!(&bypassed[0], &Route::Direct);

        let socks = parse_chromium_proxy_rules(&Proxy {
            server: "socks5://127.0.0.1:1080".to_owned(),
            bypass_list: None,
        });
        let route = socks.routes(&Url::parse("https://example.com/").unwrap());
        assert!(matches!(&route[0], Route::Through(s) if s.port == 1080));
    }

    #[test]
    fn servo_cursor_maps_standard_shapes() {
        assert_eq!(CursorShape::from_servo(Cursor::Default), CursorShape::Default);
        assert_eq!(CursorShape::from_servo(Cursor::None), CursorShape::Hidden);
        assert_eq!(
            CursorShape::from_servo(Cursor::Pointer),
            CursorShape::Named(crate::cursor::NamedCursor::Hand)
        );
        assert_eq!(
            CursorShape::from_servo(Cursor::Text),
            CursorShape::Named(crate::cursor::NamedCursor::IBeam)
        );
    }
}
