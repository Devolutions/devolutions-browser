//! Untitled Browser (pure-Rust HTML/CSS/layout/paint + Lumen JS) engine backend for `ironrdp-browser`.
//!
//! Each tab runs an `untitled_engine::Engine` on a dedicated worker thread so networking, layout, painting, and
//! JavaScript execution never block the RDP event loop. Rendered RGBA8 framebuffers are converted to BGRA with
//! minimal dirty-rect damage calculation, decoded audio routes directly to RDPSND via `set_audio_output_factory`,
//! clipboard stays process-private via `InMemoryClipboard`, and navigation/history/favicons/context-menus/find/zoom/
//! theme/proxy/accept-language/printing/prompts integrate with NOW-BROWSER 1.0.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use ironrdp_keyboard_layout::{KeyDown, KeyLocation, KeyValue, Scancode};
use ironrdp_rdpel::server::LocationFix;
use untitled_engine::embed::{CursorHint, net, write_rgba_pages_pdf};
use untitled_engine::{
    AudioOutput as UntitledAudioSink, Engine as CoreEngine, Framebuffer, InterruptHandle, KeyAction,
    KeyInput as UntitledKeyInput, ScriptDecision, SystemFont, VideoLayer,
};

use super::{
    Edit, Event, Found, HistoryEntry, InputModifiers, KeyInput, LaunchContext, MouseButtonKind, Permissions,
    Proxy, SaveDownloads, SslInfo, TabInfo, TouchInput, TouchPhase, allowed_url, http_origin_of,
    is_external_protocol_url, origin_of, zoom_level, zoom_percent,
};
use crate::cursor::{CursorShape, NamedCursor};
use crate::download::runtime::Downloads;
use crate::location::SessionViewConfig;
use crate::private_clipboard::InMemoryClipboard;
use crate::pump::Pump;
use crate::sound::{AudioOutput, CAPTURE_SAMPLE_RATE};

const INPUT_LIMIT: usize = 256;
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

/// Routes decoded stereo `f32` audio from Untitled Browser directly into RDPSND (`AudioOutput`).
struct RdpUntitledAudio {
    tab: i32,
    sound: AudioOutput,
    muted: Arc<AtomicBool>,
    audible: Arc<AtomicUsize>,
    total_frames: u64,
    left: Vec<f32>,
    right: Vec<f32>,
}

impl RdpUntitledAudio {
    fn new(tab: i32, sound: AudioOutput, muted: Arc<AtomicBool>, audible: Arc<AtomicUsize>) -> Self {
        audible.fetch_add(1, Ordering::Relaxed);
        Self {
            tab,
            sound,
            muted,
            audible,
            total_frames: 0,
            left: Vec::new(),
            right: Vec::new(),
        }
    }
}

impl Drop for RdpUntitledAudio {
    fn drop(&mut self) {
        self.audible.fetch_sub(1, Ordering::Relaxed);
        self.sound.remove_tab(self.tab);
    }
}

impl UntitledAudioSink for RdpUntitledAudio {
    fn sample_rate(&self) -> u32 {
        CAPTURE_SAMPLE_RATE
    }

    fn write(&mut self, frames: &[[f32; 2]]) {
        if frames.is_empty() || !self.sound.is_enabled() || self.muted.load(Ordering::Relaxed) {
            return;
        }
        self.left.clear();
        self.right.clear();
        self.left.reserve(frames.len());
        self.right.reserve(frames.len());
        for &[l, r] in frames {
            self.left.push(l);
            self.right.push(r);
        }
        let pts_ms = ((self.total_frames * 1_000) / u64::from(CAPTURE_SAMPLE_RATE)) as i64;
        self.total_frames = self.total_frames.saturating_add(frames.len() as u64);
        self.sound
            .push_planar_f32(self.tab, &[&self.left, &self.right], frames.len(), pts_ms);
    }

    fn clear(&mut self) {
        self.sound.remove_tab(self.tab);
    }
}

enum WorkerCommand {
    Navigate(String),
    Back,
    Forward,
    GoToHistory(i32),
    Reload,
    Viewport {
        width: u32,
        height: u32,
        scale: f32,
        dark: bool,
    },
    Active(bool),
    MouseMove {
        x: f32,
        y: f32,
        leave: bool,
        selecting: bool,
    },
    MouseClick {
        x: f32,
        y: f32,
        button: MouseButtonKind,
        pressed: bool,
    },
    ContextMenuQuery {
        x: f32,
        y: f32,
    },
    Wheel {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    Key {
        key: String,
        code: String,
        input: UntitledKeyInput,
        tab_key: bool,
        shift: bool,
    },
    Text(String),
    Edit(Edit),
    Find {
        text: String,
        forward: bool,
        match_case: bool,
        next: bool,
    },
    StopFinding,
    Eval(String),
    Close,
}

#[derive(Default)]
struct CommandQueue {
    pending: Mutex<VecDeque<WorkerCommand>>,
    ready: Condvar,
}

impl CommandQueue {
    fn push(&self, cmd: WorkerCommand) -> bool {
        let mut queue = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            (queue.back(), &cmd),
            (Some(WorkerCommand::Viewport { .. }), WorkerCommand::Viewport { .. })
                | (Some(WorkerCommand::MouseMove { .. }), WorkerCommand::MouseMove { .. })
        ) {
            queue.pop_back();
        } else if queue.len() >= INPUT_LIMIT && !matches!(cmd, WorkerCommand::Viewport { .. } | WorkerCommand::Close) {
            return false;
        }
        queue.push_back(cmd);
        self.ready.notify_one();
        true
    }

    fn receive(&self, timeout: Duration) -> Option<WorkerCommand> {
        let queue = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let (mut queue, _) = self
            .ready
            .wait_timeout_while(queue, timeout, |q| q.is_empty())
            .unwrap_or_else(|e| e.into_inner());
        queue.pop_front()
    }
}

struct RenderedFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

enum WorkerEvent {
    Url(String),
    Title(String),
    DocumentCommit,
    Loading {
        loading: bool,
        can_back: bool,
        can_forward: bool,
    },
    LoadProgress(u16),
    History {
        index: usize,
        entries: Vec<HistoryEntry>,
    },
    Favicon {
        width: u16,
        height: u16,
        png: Vec<u8>,
    },
    StatusText(String),
    Cursor(CursorShape),
    Open(String),
    ExternalProtocol(String),
    CopyText(String),
    Found(Found),
    ContextMenuAt {
        x: i32,
        y: i32,
        link_url: Option<String>,
        image_url: Option<String>,
        editable: bool,
        has_selection: bool,
        can_back: bool,
        can_forward: bool,
    },
    ScriptPrompt(Option<mpsc::Sender<ScriptDecision>>),
    Crashed(String),
}

#[derive(Default)]
struct WorkerMailbox {
    latest_frame: Option<RenderedFrame>,
    video: Option<VideoLayer>,
    events: VecDeque<WorkerEvent>,
}

#[derive(Default)]
struct TabHistory {
    entries: Vec<(HistoryEntry, Option<(f32, f32)>)>,
    index: Option<usize>,
}

struct HistoryStep {
    url: String,
    scroll: Option<(f32, f32)>,
    delta: isize,
}

impl TabHistory {
    fn push(&mut self, url: String) {
        if self.current_url() == Some(url.as_str()) {
            return;
        }
        self.entries.truncate(self.index.map_or(0, |i| i + 1));
        self.entries.push((
            HistoryEntry {
                title: url.clone(),
                url,
            },
            None,
        ));
        self.index = Some(self.entries.len() - 1);
    }

    fn replace(&mut self, url: String) {
        if let Some(i) = self.index {
            self.entries[i].0.url = url;
        } else {
            self.push(url);
        }
    }

    fn set_title(&mut self, title: &str) {
        if let Some(i) = self.index
            && !title.is_empty()
        {
            self.entries[i].0.title = title.to_owned();
        }
    }

    fn current_url(&self) -> Option<&str> {
        self.index.map(|i| self.entries[i].0.url.as_str())
    }

    fn remember_scroll(&mut self, engine: &CoreEngine) {
        if let Some(i) = self.index {
            self.entries[i].1 = engine.history_scroll();
        }
    }

    fn move_by(&mut self, offset: i32) -> Option<HistoryStep> {
        let cur = self.index?;
        let next = cur.checked_add_signed(offset as isize)?;
        if next >= self.entries.len() {
            return None;
        }
        self.index = Some(next);
        Some(HistoryStep {
            url: self.entries[next].0.url.clone(),
            scroll: self.entries[next].1,
            delta: offset as isize,
        })
    }

    fn can_back(&self) -> bool {
        self.index.is_some_and(|i| i > 0)
    }

    fn can_forward(&self) -> bool {
        self.index.is_some_and(|i| i + 1 < self.entries.len())
    }

    fn snapshot(&self) -> (usize, Vec<HistoryEntry>) {
        (
            self.index.unwrap_or(0),
            self.entries.iter().map(|(e, _)| e.clone()).collect(),
        )
    }
}

struct TabWorkerState {
    engine: CoreEngine,
    history: TabHistory,
    mailbox: Arc<Mutex<WorkerMailbox>>,
    pump: Arc<Pump>,
    clipboard: InMemoryClipboard,
    active: bool,
    current_url: String,
    current_title: String,
    hover_link: Option<String>,
    last_cursor: CursorShape,
    last_favicon_len: usize,
    viewport_w: u32,
    viewport_h: u32,
    scale: f32,
    dark: bool,
}

struct WorkerInit {
    tab: i32,
    mailbox: Arc<Mutex<WorkerMailbox>>,
    pump: Arc<Pump>,
    clipboard: InMemoryClipboard,
    sound: AudioOutput,
    muted: Arc<AtomicBool>,
    audible: Arc<AtomicUsize>,
    width: u32,
    height: u32,
    scale: f32,
    dark: bool,
}

impl TabWorkerState {
    fn new(init: WorkerInit) -> Self {
        let WorkerInit {
            tab,
            mailbox,
            pump,
            clipboard,
            sound,
            muted,
            audible,
            width,
            height,
            scale,
            dark,
        } = init;
        static FONT: OnceLock<Option<SystemFont>> = OnceLock::new();
        let font = FONT.get_or_init(SystemFont::load).clone();
        let mut engine = match font {
            Some(f) => CoreEngine::with_default_font(f),
            None => CoreEngine::new(),
        };
        engine.set_viewport(width.max(1), height.max(1), scale.max(0.25));
        engine.set_color_scheme(dark);
        let audio_factory = {
            let sound = sound.clone();
            let muted = Arc::clone(&muted);
            let audible = Arc::clone(&audible);
            Arc::new(move || -> Option<Box<dyn UntitledAudioSink>> {
                Some(Box::new(RdpUntitledAudio::new(
                    tab,
                    sound.clone(),
                    Arc::clone(&muted),
                    Arc::clone(&audible),
                )))
            })
        };
        engine.set_audio_output_factory(audio_factory);
        engine.enable_background_media();
        {
            let wake_pump = Arc::clone(&pump);
            engine.set_video_waker(Arc::new(move || wake_pump.schedule(0)));
        }
        {
            let prompt_mailbox = Arc::clone(&mailbox);
            let prompt_pump = Arc::clone(&pump);
            engine.set_script_prompt(Arc::new(move |reply| {
                if let Ok(mut mb) = prompt_mailbox.lock() {
                    mb.events.push_back(WorkerEvent::ScriptPrompt(reply));
                }
                prompt_pump.schedule(0);
            }));
        }
        engine.defer_startup_tasks();
        engine.prepare_navigation();

        Self {
            engine,
            history: TabHistory::default(),
            mailbox,
            pump,
            clipboard,
            active: true,
            current_url: String::new(),
            current_title: String::new(),
            hover_link: None,
            last_cursor: CursorShape::Default,
            last_favicon_len: 0,
            viewport_w: width.max(1),
            viewport_h: height.max(1),
            scale: scale.max(0.25),
            dark,
        }
    }

    fn emit(&self, ev: WorkerEvent) {
        if let Ok(mut mb) = self.mailbox.lock() {
            if mb.events.len() >= 256 {
                mb.events.pop_front();
            }
            mb.events.push_back(ev);
        }
        self.pump.schedule(0);
    }

    fn store_framebuffer(&self, fb: Framebuffer, video: Option<VideoLayer>) {
        let row_bytes = (fb.width as usize) * 4;
        let rgba = if fb.stride as usize == row_bytes {
            fb.pixels
        } else {
            fb.pixels
                .chunks_exact(fb.stride as usize)
                .flat_map(|row| row[..row_bytes].iter().copied())
                .collect()
        };
        if let Ok(mut mb) = self.mailbox.lock() {
            mb.latest_frame = Some(RenderedFrame {
                width: fb.width,
                height: fb.height,
                rgba,
            });
            mb.video = video;
        }
        self.pump.schedule(0);
    }

    fn publish_render(&mut self) {
        let fb = self.engine.render_owned();
        let video = self.engine.take_video_layer();
        self.store_framebuffer(fb, video);
        self.sync_metadata(false);
    }

    fn sync_metadata(&mut self, loading: bool) {
        if let Some(title) = self.engine.title()
            && !title.is_empty()
            && title != self.current_title
        {
            self.current_title = title.clone();
            self.history.set_title(&title);
            self.emit(WorkerEvent::Title(title));
            let (index, entries) = self.history.snapshot();
            self.emit(WorkerEvent::History { index, entries });
        }
        if !loading
            && let Some((rgba, w, h)) = self.engine.favicon()
            && w > 0
            && h > 0
            && w <= 256
            && h <= 256
            && rgba.len() != self.last_favicon_len
        {
            self.last_favicon_len = rgba.len();
            let mut png_bytes = Vec::new();
            let ok = {
                let mut enc = png::Encoder::new(&mut png_bytes, w, h);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                enc.write_header()
                    .ok()
                    .is_some_and(|mut writer| writer.write_image_data(rgba).is_ok())
            };
            if ok && let (Ok(w16), Ok(h16)) = (u16::try_from(w), u16::try_from(h)) {
                self.emit(WorkerEvent::Favicon {
                    width: w16,
                    height: h16,
                    png: png_bytes,
                });
            }
        }
    }

    fn navigate(&mut self, url: String, new_entry: bool, body: Option<&str>, scroll: Option<(f32, f32)>) {
        if !allowed_url(&url) {
            if is_external_protocol_url(&url) {
                self.emit(WorkerEvent::ExternalProtocol(url));
            }
            return;
        }
        if new_entry {
            self.history.remember_scroll(&self.engine);
        }
        self.current_url = url.clone();
        self.last_favicon_len = 0;
        self.hover_link = None;
        self.emit(WorkerEvent::DocumentCommit);
        self.emit(WorkerEvent::Url(url.clone()));
        self.emit(WorkerEvent::LoadProgress(150));
        self.emit(WorkerEvent::Loading {
            loading: true,
            can_back: self.history.can_back(),
            can_forward: self.history.can_forward(),
        });

        let mailbox = Arc::clone(&self.mailbox);
        let pump = Arc::clone(&self.pump);
        let _status = self.engine.load_page_with_body(&url, body, |frame| {
            let row_bytes = (frame.width as usize) * 4;
            let rgba = if frame.stride as usize == row_bytes {
                frame.pixels
            } else {
                frame
                    .pixels
                    .chunks_exact(frame.stride as usize)
                    .flat_map(|row| row[..row_bytes].iter().copied())
                    .collect()
            };
            if let Ok(mut mb) = mailbox.lock() {
                mb.latest_frame = Some(RenderedFrame {
                    width: frame.width,
                    height: frame.height,
                    rgba,
                });
            }
            pump.schedule(0);
        });

        let final_url = self.engine.current_url().unwrap_or(&url).to_owned();
        if new_entry {
            self.history.push(final_url.clone());
        } else {
            self.history.replace(final_url.clone());
        }
        self.current_url = final_url.clone();
        self.engine.restore_history_scroll(scroll);
        // Install the NOW-BROWSER main-world helper bridge so notification/media actions work via eval_js.
        let _ = self
            .engine
            .console_eval(crate::page_bridge::build_main_bridge_script());

        let fb = self.engine.render_owned();
        let video = self.engine.take_video_layer();
        self.store_framebuffer(fb, video);

        let title = self
            .engine
            .title()
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| final_url.clone());
        self.current_title = title.clone();
        self.history.set_title(&title);
        let (index, entries) = self.history.snapshot();

        self.emit(WorkerEvent::Url(final_url));
        self.emit(WorkerEvent::Title(title));
        self.emit(WorkerEvent::History { index, entries });
        self.emit(WorkerEvent::LoadProgress(1000));
        self.emit(WorkerEvent::Loading {
            loading: false,
            can_back: self.history.can_back(),
            can_forward: self.history.can_forward(),
        });
        self.sync_metadata(false);
        self.engine.prepare_navigation();
    }

    fn follow_page_navigation(&mut self, shutdown: &AtomicBool) {
        if shutdown.load(Ordering::Relaxed) {
            return;
        }
        if let Some(url) = self.engine.take_new_tab_request() {
            if allowed_url(&url) {
                self.emit(WorkerEvent::Open(url));
            } else if is_external_protocol_url(&url) {
                self.emit(WorkerEvent::ExternalProtocol(url));
            }
        }
        for (href, replace) in self.engine.take_history_changes() {
            if replace {
                self.history.replace(href.clone());
            } else {
                self.history.push(href.clone());
            }
            self.current_url = href.clone();
            self.emit(WorkerEvent::Url(href));
            let (index, entries) = self.history.snapshot();
            self.emit(WorkerEvent::History { index, entries });
        }
        if let Some((url, replace, body)) = self.engine.take_navigation_with_body() {
            if is_external_protocol_url(&url) {
                self.emit(WorkerEvent::ExternalProtocol(url));
                return;
            }
            if !allowed_url(&url) {
                return;
            }
            let fragment = body.is_none() && CoreEngine::is_fragment_navigation(&self.current_url, &url);
            if fragment {
                if replace {
                    self.history.replace(url.clone());
                } else {
                    self.history.push(url.clone());
                }
                self.current_url = url.clone();
                self.emit(WorkerEvent::Url(url));
                self.publish_render();
            } else {
                self.navigate(url, !replace, body.as_deref(), None);
            }
        }
    }

    fn run(mut self, receiver: Arc<CommandQueue>, shutdown: &AtomicBool) {
        let mut last_tick = Instant::now();
        while !shutdown.load(Ordering::Relaxed) {
            let delay = if self.active || self.engine.needs_audio_ticks() {
                Duration::from_millis(16)
            } else {
                Duration::from_millis(200)
            };
            let cmd = receiver.receive(delay.saturating_sub(last_tick.elapsed()));
            if shutdown.load(Ordering::Relaxed) {
                break;
            }
            if let Some(cmd) = cmd {
                if matches!(cmd, WorkerCommand::Close) {
                    break;
                }
                self.handle(cmd);
            }
            if last_tick.elapsed() >= delay && !shutdown.load(Ordering::Relaxed) {
                last_tick = Instant::now();
                if self.engine.tick() {
                    if let Some(fb) = self.engine.take_framebuffer() {
                        let video = self.engine.take_video_layer();
                        self.store_framebuffer(fb, video);
                        self.sync_metadata(false);
                    } else {
                        self.publish_render();
                    }
                }
            }
            self.follow_page_navigation(shutdown);
        }
    }

    fn handle(&mut self, cmd: WorkerCommand) {
        let dirty = match cmd {
            WorkerCommand::Navigate(url) => {
                self.navigate(url, true, None, None);
                return;
            }
            WorkerCommand::Back => {
                self.history.remember_scroll(&self.engine);
                if let Some(step) = self.history.move_by(-1) {
                    if self.engine.traverse_history_entry(&step.url, step.delta) {
                        self.current_url = step.url.clone();
                        self.emit(WorkerEvent::Url(step.url));
                        self.publish_render();
                    } else {
                        self.navigate(step.url, false, None, step.scroll);
                    }
                }
                return;
            }
            WorkerCommand::Forward => {
                self.history.remember_scroll(&self.engine);
                if let Some(step) = self.history.move_by(1) {
                    if self.engine.traverse_history_entry(&step.url, step.delta) {
                        self.current_url = step.url.clone();
                        self.emit(WorkerEvent::Url(step.url));
                        self.publish_render();
                    } else {
                        self.navigate(step.url, false, None, step.scroll);
                    }
                }
                return;
            }
            WorkerCommand::GoToHistory(offset) => {
                self.history.remember_scroll(&self.engine);
                if let Some(step) = self.history.move_by(offset) {
                    if self.engine.traverse_history_entry(&step.url, step.delta) {
                        self.current_url = step.url.clone();
                        self.emit(WorkerEvent::Url(step.url));
                        self.publish_render();
                    } else {
                        self.navigate(step.url, false, None, step.scroll);
                    }
                }
                return;
            }
            WorkerCommand::Reload => {
                if let Some(url) = self.history.current_url().map(str::to_owned) {
                    self.navigate(url, false, None, None);
                }
                return;
            }
            WorkerCommand::Viewport {
                width,
                height,
                scale,
                dark,
            } => {
                self.viewport_w = width.max(1);
                self.viewport_h = height.max(1);
                self.scale = scale.max(0.25);
                self.dark = dark;
                self.engine.set_viewport(self.viewport_w, self.viewport_h, self.scale);
                self.engine.set_color_scheme(dark);
                !self.current_url.is_empty()
            }
            WorkerCommand::Active(active) => {
                self.active = active;
                active && !self.current_url.is_empty()
            }
            WorkerCommand::MouseMove {
                x,
                y,
                leave,
                selecting,
            } => {
                if leave {
                    if self.hover_link.take().is_some() {
                        self.emit(WorkerEvent::StatusText(String::new()));
                    }
                    if self.last_cursor != CursorShape::Default {
                        self.last_cursor = CursorShape::Default;
                        self.emit(WorkerEvent::Cursor(CursorShape::Default));
                    }
                    false
                } else {
                    let link = self.engine.link_at(x, y);
                    if link != self.hover_link {
                        self.hover_link = link.clone();
                        self.emit(WorkerEvent::StatusText(link.unwrap_or_default()));
                    }
                    let shape = match self.engine.cursor_at(x, y) {
                        CursorHint::Default => CursorShape::Default,
                        CursorHint::Pointer => CursorShape::Named(NamedCursor::Hand),
                        CursorHint::Text => CursorShape::Named(NamedCursor::IBeam),
                    };
                    if shape != self.last_cursor {
                        self.last_cursor = shape.clone();
                        self.emit(WorkerEvent::Cursor(shape));
                    }
                    if selecting {
                        self.engine.selection_extend(x, y);
                        true
                    } else {
                        self.engine.dispatch_move(x, y)
                    }
                }
            }
            WorkerCommand::MouseClick {
                x,
                y,
                button,
                pressed,
            } => match button {
                MouseButtonKind::Left => {
                    if pressed {
                        self.engine.selection_start(x, y);
                        self.engine.dispatch_mouse("mousedown", x, y)
                    } else {
                        let up = self.engine.dispatch_mouse("mouseup", x, y);
                        let click = self.engine.dispatch_click(x, y);
                        up || click
                    }
                }
                MouseButtonKind::Middle => {
                    if !pressed
                        && let Some(link) = self.engine.link_at(x, y)
                        && allowed_url(&link)
                    {
                        self.emit(WorkerEvent::Open(link));
                    }
                    false
                }
                MouseButtonKind::Right => {
                    if pressed {
                        self.engine.dispatch_mouse("mousedown", x, y)
                    } else {
                        self.engine.dispatch_mouse("mouseup", x, y)
                    }
                }
            },
            WorkerCommand::ContextMenuQuery { x, y } => {
                let link_url = self.engine.link_at(x, y);
                let image_url = self.engine.image_at(x, y);
                let editable = self.engine.is_editable_at(x, y);
                let has_selection = self.engine.has_selection();
                self.emit(WorkerEvent::ContextMenuAt {
                    x: x.round() as i32,
                    y: y.round() as i32,
                    link_url,
                    image_url,
                    editable,
                    has_selection,
                    can_back: self.history.can_back(),
                    can_forward: self.history.can_forward(),
                });
                false
            }
            WorkerCommand::Wheel { x, y, dx, dy } => {
                if dx != 0.0 {
                    self.engine.scroll_horizontal_at(x, y, dx);
                }
                if dy != 0.0 {
                    self.engine.scroll_at(x, y, dy);
                }
                true
            }
            WorkerCommand::Key {
                key,
                code,
                input,
                tab_key,
                shift,
            } => {
                if input.ctrl && input.action == KeyAction::Down {
                    match key.to_ascii_lowercase().as_str() {
                        "c" => {
                            let selected = self.engine.selected_text();
                            if !selected.is_empty() {
                                self.clipboard.set_text(selected.clone());
                                self.emit(WorkerEvent::CopyText(selected));
                            }
                            return;
                        }
                        "v" => {
                            let text = self.clipboard.get_text();
                            if !text.is_empty() {
                                let mut changed = false;
                                for ch in text.chars() {
                                    changed |= self.engine.dispatch_key(&ch.to_string(), "");
                                }
                                if changed {
                                    self.publish_render();
                                }
                            }
                            return;
                        }
                        _ => {}
                    }
                }
                if tab_key && input.action == KeyAction::Down {
                    self.engine.dispatch_tab(shift)
                } else {
                    self.engine.dispatch_key_input(&key, &code, input)
                }
            }
            WorkerCommand::Text(text) => {
                let mut changed = false;
                for ch in text.chars() {
                    changed |= self.engine.dispatch_key(&ch.to_string(), "");
                }
                changed
            }
            WorkerCommand::Edit(edit) => match edit {
                Edit::Copy | Edit::Cut => {
                    let selected = self.engine.selected_text();
                    if !selected.is_empty() {
                        self.clipboard.set_text(selected.clone());
                        self.emit(WorkerEvent::CopyText(selected));
                    }
                    if edit == Edit::Cut {
                        self.engine.dispatch_key("Backspace", "Backspace")
                    } else {
                        false
                    }
                }
                Edit::Paste | Edit::PastePlain => {
                    let text = self.clipboard.get_text();
                    let mut changed = false;
                    for ch in text.chars() {
                        changed |= self.engine.dispatch_key(&ch.to_string(), "");
                    }
                    changed
                }
                Edit::Delete => self.engine.dispatch_key("Delete", "Delete"),
                Edit::SelectAll => {
                    let _ = self.engine.console_eval(
                        "(function(){var el=document.activeElement;if(el&&typeof el.select==='function'){el.select();}})()",
                    );
                    true
                }
                Edit::Undo | Edit::Redo => false,
            },
            WorkerCommand::Find {
                text,
                forward,
                match_case,
                next,
            } => {
                let q = serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".to_owned());
                let js = format!(
                    r#"(function(q,fwd,cs,nxt){{
var st=window.__nowFindState||(window.__nowFindState={{q:'',cs:false,idx:-1,nodes:[]}});
if(!nxt||st.q!==q||st.cs!==cs){{
  st.q=q;st.cs=cs;st.idx=-1;st.nodes=[];
  if(q){{
    var needle=cs?q:q.toLowerCase();
    var w=document.createTreeWalker(document.body||document.documentElement,4);
    var n;
    while((n=w.nextNode())){{
      var s=n.nodeValue||'';
      var hay=cs?s:s.toLowerCase();
      if(hay.indexOf(needle)!==-1&&n.parentElement)st.nodes.push(n.parentElement);
    }}
  }}
}}
if(!st.nodes.length)return '0/0';
if(fwd)st.idx=(st.idx+1)%st.nodes.length;
else st.idx=(st.idx<=0?st.nodes.length-1:st.idx-1);
var el=st.nodes[st.idx];
if(el&&typeof el.scrollIntoView==='function')el.scrollIntoView();
return (st.idx+1)+'/'+st.nodes.length;
}})({q},{forward},{match_case},{next})"#
                );
                let out = self.engine.console_eval(&js);
                let trimmed = out.trim().trim_matches('"');
                let (active, matches) = trimmed
                    .split_once('/')
                    .and_then(|(a, m)| Some((a.parse::<u32>().ok()?, m.parse::<u32>().ok()?)))
                    .unwrap_or((0, 0));
                self.emit(WorkerEvent::Found(Found {
                    matches,
                    active,
                    rect: now_browser_pdu::NowBrowserRect::default(),
                    last: true,
                }));
                matches > 0
            }
            WorkerCommand::StopFinding => {
                let _ = self.engine.console_eval("delete window.__nowFindState;");
                false
            }
            WorkerCommand::Eval(code) => {
                let _ = self.engine.console_eval(&code);
                true
            }
            WorkerCommand::Close => false,
        };
        if dirty {
            self.publish_render();
        }
    }
}

struct Tab {
    commands: Arc<CommandQueue>,
    mailbox: Arc<Mutex<WorkerMailbox>>,
    interrupt: Arc<Mutex<Option<InterruptHandle>>>,
    shutdown: Arc<AtomicBool>,
    url: String,
    origin: String,
    history: Vec<HistoryEntry>,
    history_index: usize,
    user_zoom: f64,
    muted: Arc<AtomicBool>,
    audible: Arc<AtomicUsize>,
    ssl: Option<SslInfo>,
    prev_bgra: Vec<u8>,
    last_rgba: Option<(u32, u32, Vec<u8>)>,
    painted_generation: Option<(u64, u16, u16)>,
    left_pressed: bool,
    touch_last: Option<(i32, f32, f32, bool)>,
    script_prompt_id: Option<u64>,
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Ok(guard) = self.interrupt.lock()
            && let Some(handle) = guard.as_ref()
        {
            handle.shutdown();
        }
        self.commands.push(WorkerCommand::Close);
    }
}

struct OpenContextMenu {
    tab: i32,
    link_url: Option<String>,
    image_url: Option<String>,
}

pub struct Engine {
    tabs: RefCell<BTreeMap<i32, Tab>>,
    active_tab: Cell<Option<i32>>,
    size: Cell<(u16, u16)>,
    generation: Cell<u64>,
    events: RefCell<VecDeque<Event>>,
    buffers: RefCell<Vec<Vec<u8>>>,
    clipboard: InMemoryClipboard,
    downloads: Downloads,
    dvc_downloads: crate::dvc_transfer::DvcPushDownloadManager,
    save_downloads: SaveDownloads,
    permissions: Permissions,
    site_permission_overrides: RefCell<BTreeMap<(String, u16), now_browser_pdu::NowBrowserSitePermissionSetting>>,
    client_browser_handoff: Cell<bool>,
    context_menus: RefCell<BTreeMap<u64, OpenContextMenu>>,
    next_menu_id: Cell<u64>,
    next_chooser_id: Cell<u64>,
    next_prompt_id: Cell<u64>,
    script_prompts: RefCell<BTreeMap<u64, mpsc::Sender<ScriptDecision>>>,
    sound: AudioOutput,
    pump: Arc<Pump>,
    session_view: SessionViewConfig,
    color_scheme_dark: Option<bool>,
}

impl Engine {
    #[expect(clippy::too_many_arguments, reason = "matches native::Engine::new contract")]
    pub fn new(
        _launch: &LaunchContext<'_>,
        _profile: &Path,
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
        let _ = std::fs::OpenOptions::new().create(true).append(true).open(log_file);
        if let Some(proxy) = proxy {
            net::set_proxy(Some(proxy.server), proxy.bypass_list);
        } else {
            net::set_proxy(None, None);
        }
        Ok(Self {
            tabs: RefCell::new(BTreeMap::new()),
            active_tab: Cell::new(None),
            size: Cell::new((1280, 720)),
            generation: Cell::new(0),
            events: RefCell::new(VecDeque::new()),
            buffers: RefCell::new(Vec::new()),
            clipboard: InMemoryClipboard::new(),
            downloads,
            dvc_downloads,
            save_downloads,
            permissions,
            site_permission_overrides: RefCell::new(BTreeMap::new()),
            client_browser_handoff: Cell::new(false),
            context_menus: RefCell::new(BTreeMap::new()),
            next_menu_id: Cell::new(0),
            next_chooser_id: Cell::new(0),
            next_prompt_id: Cell::new(0),
            script_prompts: RefCell::new(BTreeMap::new()),
            sound,
            pump,
            session_view: SessionViewConfig::default(),
            color_scheme_dark: None,
        })
    }

    fn effective_scale(&self, user_zoom: f64) -> f32 {
        let hidpi = self.session_view.scale();
        let zoom_factor = f64::from(zoom_percent(user_zoom)) / 100.0;
        (hidpi * zoom_factor).clamp(0.25, 5.0) as f32
    }

    fn push_viewport(&self, entry: &Tab) {
        let (w, h) = self.size.get();
        let scale = self.effective_scale(entry.user_zoom);
        let dark = self.color_scheme_dark.unwrap_or(false);
        let logical_w = ((f64::from(w.max(1))) / f64::from(scale)).round().max(1.0) as u32;
        let logical_h = ((f64::from(h.max(1))) / f64::from(scale)).round().max(1.0) as u32;
        entry.commands.push(WorkerCommand::Viewport {
            width: logical_w,
            height: logical_h,
            scale,
            dark,
        });
    }

    pub fn create(&mut self, tab: i32, url: &str, width: u16, height: u16, generation: u64) -> anyhow::Result<()> {
        let w = width.max(1);
        let h = height.max(1);
        self.size.set((w, h));
        self.generation.set(generation);

        let commands = Arc::new(CommandQueue::default());
        let mailbox = Arc::new(Mutex::new(WorkerMailbox::default()));
        let interrupt = Arc::new(Mutex::new(None));
        let shutdown = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(false));
        let audible = Arc::new(AtomicUsize::new(0));

        let scale = self.effective_scale(0.0);
        let dark = self.color_scheme_dark.unwrap_or(false);
        let logical_w = ((f64::from(w)) / f64::from(scale)).round().max(1.0) as u32;
        let logical_h = ((f64::from(h)) / f64::from(scale)).round().max(1.0) as u32;

        let worker_commands = Arc::clone(&commands);
        let worker_mailbox = Arc::clone(&mailbox);
        let worker_interrupt = Arc::clone(&interrupt);
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_pump = Arc::clone(&self.pump);
        let worker_clipboard = self.clipboard.clone();
        let worker_sound = self.sound.clone();
        let worker_muted = Arc::clone(&muted);
        let worker_audible = Arc::clone(&audible);

        std::thread::Builder::new()
            .name(format!("untitled-tab-{tab}"))
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let state = TabWorkerState::new(WorkerInit {
                        tab,
                        mailbox: Arc::clone(&worker_mailbox),
                        pump: Arc::clone(&worker_pump),
                        clipboard: worker_clipboard,
                        sound: worker_sound,
                        muted: worker_muted,
                        audible: worker_audible,
                        width: logical_w,
                        height: logical_h,
                        scale,
                        dark,
                    });
                    *worker_interrupt.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some(state.engine.interrupt_handle());
                    state.run(worker_commands, &worker_shutdown);
                }));
                worker_shutdown.store(true, Ordering::Release);
                if result.is_err() {
                    if let Ok(mut mb) = worker_mailbox.lock() {
                        mb.events.push_back(WorkerEvent::Crashed(
                            "Untitled Browser tab engine stopped unexpectedly".to_owned(),
                        ));
                    }
                    worker_pump.schedule(0);
                }
            })
            .context("failed to spawn Untitled Browser tab worker thread")?;

        commands.push(WorkerCommand::Navigate(url.to_owned()));

        self.tabs.borrow_mut().insert(
            tab,
            Tab {
                commands,
                mailbox,
                interrupt,
                shutdown,
                url: url.to_owned(),
                origin: http_origin_of(url).unwrap_or_default(),
                history: vec![HistoryEntry {
                    title: url.to_owned(),
                    url: url.to_owned(),
                }],
                history_index: 0,
                user_zoom: 0.0,
                muted,
                audible,
                ssl: Some(ssl_info_for_url(url)),
                prev_bgra: Vec::new(),
                last_rgba: None,
                painted_generation: None,
                left_pressed: false,
                touch_last: None,
                script_prompt_id: None,
            },
        );
        self.activate(tab);
        Ok(())
    }

    pub fn activate(&self, active: i32) {
        self.active_tab.set(Some(active));
        let mut tabs = self.tabs.borrow_mut();
        for (&id, entry) in tabs.iter_mut() {
            let is_active = id == active;
            entry.commands.push(WorkerCommand::Active(is_active));
            if is_active {
                entry.painted_generation = None;
            }
        }
        self.pump.schedule(0);
    }

    pub fn resize(&self, width: u16, height: u16, generation: u64) {
        let w = width.max(1);
        let h = height.max(1);
        self.size.set((w, h));
        self.generation.set(generation);
        for entry in self.tabs.borrow_mut().values_mut() {
            entry.painted_generation = None;
            self.push_viewport(entry);
        }
        self.pump.schedule(0);
    }

    pub fn close(&self, tab: i32) -> anyhow::Result<()> {
        self.dismiss_tab_context_menus(tab);
        if let Some(entry) = self.tabs.borrow_mut().remove(&tab) {
            if let Some(pid) = entry.script_prompt_id {
                self.script_prompts.borrow_mut().remove(&pid);
                self.events.borrow_mut().push_back(Event::PromptGone(pid));
            }
            drop(entry);
        }
        if self.active_tab.get() == Some(tab) {
            self.active_tab.set(None);
        }
        self.events.borrow_mut().push_back(Event::Closed(tab));
        Ok(())
    }

    pub fn load_url(&self, tab: i32, url: &str) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.commands.push(WorkerCommand::Navigate(url.to_owned()));
        }
    }

    pub fn go_back(&self, tab: i32) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.commands.push(WorkerCommand::Back);
        }
    }

    pub fn go_forward(&self, tab: i32) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.commands.push(WorkerCommand::Forward);
        }
    }

    pub fn reload(&self, tab: i32) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.commands.push(WorkerCommand::Reload);
        }
    }

    pub fn reload_ignore_cache(&self, tab: i32) {
        self.reload(tab);
    }

    pub fn stop_load(&self, tab: i32) {
        if let Some(entry) = self.tabs.borrow().get(&tab)
            && let Ok(guard) = entry.interrupt.lock()
            && let Some(handle) = guard.as_ref()
        {
            handle.interrupt();
        }
    }

    pub fn set_focus(&self, _tab: i32, _focused: bool) {}

    pub fn send_mouse_move(&self, tab: i32, x: i32, y: i32, leave: bool, _modifiers: InputModifiers) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.commands.push(WorkerCommand::MouseMove {
                x: x as f32,
                y: y as f32,
                leave,
                selecting: entry.left_pressed,
            });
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
        if let Some(entry) = self.tabs.borrow_mut().get_mut(&tab) {
            if button == MouseButtonKind::Left {
                entry.left_pressed = pressed;
            }
            entry.commands.push(WorkerCommand::MouseClick {
                x: x as f32,
                y: y as f32,
                button,
                pressed,
            });
            if button == MouseButtonKind::Right && !pressed {
                entry.commands.push(WorkerCommand::ContextMenuQuery {
                    x: x as f32,
                    y: y as f32,
                });
            }
        }
    }

    pub fn send_mouse_wheel(&self, tab: i32, x: i32, y: i32, delta_x: i32, delta_y: i32, _modifiers: InputModifiers) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            // RDP wheel delta is positive-up; Untitled Browser scroll_at is positive-down.
            entry.commands.push(WorkerCommand::Wheel {
                x: x as f32,
                y: y as f32,
                dx: -(delta_x as f32),
                dy: -(delta_y as f32),
            });
        }
    }

    pub fn send_unicode_char(&self, tab: i32, unit: u16, _modifiers: InputModifiers) {
        let Some(ch) = char::from_u32(u32::from(unit)) else {
            return;
        };
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.commands.push(WorkerCommand::Text(ch.to_string()));
        }
    }

    pub fn send_key_down(&self, tab: i32, key: &KeyInput) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            let (dom_key, dom_code, tab_key) = dom_key_and_code(&key.down, key.scancode);
            let input = to_untitled_key_input(key.modifiers, key.down.location, KeyAction::Down);
            entry.commands.push(WorkerCommand::Key {
                key: dom_key,
                code: dom_code,
                input,
                tab_key,
                shift: key.modifiers.shift,
            });
        }
    }

    pub fn send_key_up(&self, tab: i32, key: &KeyInput, _system_key: bool, modifiers: InputModifiers) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            let (dom_key, dom_code, tab_key) = dom_key_and_code(&key.down, key.scancode);
            let input = to_untitled_key_input(modifiers, key.down.location, KeyAction::Up);
            entry.commands.push(WorkerCommand::Key {
                key: dom_key,
                code: dom_code,
                input,
                tab_key,
                shift: modifiers.shift,
            });
        }
    }

    pub fn send_touch(&self, tab: i32, touch: &TouchInput) {
        let mut tabs = self.tabs.borrow_mut();
        let Some(entry) = tabs.get_mut(&tab) else {
            return;
        };
        match touch.phase {
            TouchPhase::Pressed => {
                entry.touch_last = Some((touch.id, touch.x, touch.y, false));
            }
            TouchPhase::Moved => {
                if let Some((id, last_x, last_y, moved)) = &mut entry.touch_last
                    && *id == touch.id
                {
                    let dx = *last_x - touch.x;
                    let dy = *last_y - touch.y;
                    if dx.abs() > 2.0 || dy.abs() > 2.0 {
                        *moved = true;
                        entry.commands.push(WorkerCommand::Wheel {
                            x: touch.x,
                            y: touch.y,
                            dx,
                            dy,
                        });
                        *last_x = touch.x;
                        *last_y = touch.y;
                    }
                }
            }
            TouchPhase::Released => {
                if let Some((id, _, _, moved)) = entry.touch_last.take()
                    && id == touch.id
                    && !moved
                {
                    entry.commands.push(WorkerCommand::MouseClick {
                        x: touch.x,
                        y: touch.y,
                        button: MouseButtonKind::Left,
                        pressed: true,
                    });
                    entry.commands.push(WorkerCommand::MouseClick {
                        x: touch.x,
                        y: touch.y,
                        button: MouseButtonKind::Left,
                        pressed: false,
                    });
                }
            }
            TouchPhase::Cancelled => {
                entry.touch_last = None;
            }
        }
    }

    pub fn finish_file_chooser(&self, _id: u64, _paths: Option<&[PathBuf]>) {}

    pub fn finish_prompt(&self, id: u64, answer: &crate::prompt::Answer) {
        if let Some(reply) = self.script_prompts.borrow_mut().remove(&id) {
            let decision = match answer {
                crate::prompt::Answer::Allow(_) => ScriptDecision::Stop,
                _ => ScriptDecision::Wait,
            };
            let _ = reply.send(decision);
        }
    }

    pub fn forget_prompt(&self, id: u64) {
        self.script_prompts.borrow_mut().remove(&id);
    }

    pub fn finish_context_menu(&self, id: u64, command_id: Option<i32>) {
        let Some(entry) = self.context_menus.borrow_mut().remove(&id) else {
            return;
        };
        let Some(cmd) = command_id else {
            return;
        };
        match cmd {
            MENU_OPEN_LINK_NEW_TAB => {
                if let Some(url) = entry.link_url {
                    self.events.borrow_mut().push_back(Event::Open(url));
                }
            }
            MENU_OPEN_LINK_LOCAL_BROWSER => {
                if let Some(url) = entry.link_url {
                    self.events
                        .borrow_mut()
                        .push_back(Event::OpenInClientBrowser { tab: entry.tab, url });
                }
            }
            MENU_COPY_LINK => {
                if let Some(url) = entry.link_url {
                    self.events.borrow_mut().push_back(Event::CopyText(url));
                }
            }
            MENU_OPEN_IMAGE_NEW_TAB => {
                if let Some(url) = entry.image_url {
                    self.events.borrow_mut().push_back(Event::Open(url));
                }
            }
            MENU_COPY_IMAGE_URL => {
                if let Some(url) = entry.image_url {
                    self.events.borrow_mut().push_back(Event::CopyText(url));
                }
            }
            MENU_PRINT => {
                self.events.borrow_mut().push_back(Event::PrintTab(entry.tab));
            }
            MENU_CUT => self.edit(entry.tab, Edit::Cut),
            MENU_COPY => self.edit(entry.tab, Edit::Copy),
            MENU_PASTE => self.edit(entry.tab, Edit::Paste),
            MENU_SELECT_ALL => self.edit(entry.tab, Edit::SelectAll),
            MENU_BACK => self.go_back(entry.tab),
            MENU_FORWARD => self.go_forward(entry.tab),
            MENU_RELOAD => self.reload(entry.tab),
            _ => {}
        }
    }

    pub fn dismiss_tab_context_menus(&self, tab: i32) {
        self.context_menus.borrow_mut().retain(|_, m| m.tab != tab);
    }

    pub fn dismiss_all_context_menus(&self) {
        self.context_menus.borrow_mut().clear();
    }

    pub fn cancel_downloads(&self) {
        self.downloads.cancel_all();
    }

    pub fn cancel_download(&self, id: u32) {
        self.downloads.cancel(id);
        self.dvc_downloads.cancel(id);
    }

    pub fn listed_downloads(&self) -> Vec<crate::download::Listed> {
        self.downloads.listed()
    }

    pub fn find(&self, tab: i32, text: &str, forward: bool, match_case: bool, next: bool) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.commands.push(WorkerCommand::Find {
                text: text.to_owned(),
                forward,
                match_case,
                next,
            });
        }
    }

    pub fn stop_finding(&self, tab: i32, _clear: bool) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.commands.push(WorkerCommand::StopFinding);
        }
    }

    pub fn go_to_history(&mut self, tab: i32, offset: i32) -> anyhow::Result<()> {
        let tabs = self.tabs.borrow();
        let entry = tabs.get(&tab).context("unknown browser tab")?;
        entry.commands.push(WorkerCommand::GoToHistory(offset));
        Ok(())
    }

    pub fn history(&self, tab: i32) -> Option<(usize, Vec<HistoryEntry>)> {
        let tabs = self.tabs.borrow();
        let entry = tabs.get(&tab)?;
        Some((entry.history_index, entry.history.clone()))
    }

    pub fn downloads_available(&self) -> bool {
        self.downloads.available().is_ok()
    }

    pub fn pause_download(&self, _id: u32, _pause: bool) {}

    pub fn download_paused(&self, _id: u32) -> bool {
        false
    }

    pub fn cancel_save_download(&self, _id: u32) {}

    pub fn chooser_id(&self) -> u64 {
        let id = self.next_chooser_id.get().wrapping_add(1).max(1);
        self.next_chooser_id.set(id);
        id
    }

    fn capture_tab_rgba(&self, tab: i32) -> Option<(u32, u32, Vec<u8>)> {
        self.tabs.borrow().get(&tab)?.last_rgba.clone()
    }

    pub fn print_to_pdf(&self, tab: i32, title: &str) -> anyhow::Result<()> {
        let (w, h, rgba) = self
            .capture_tab_rgba(tab)
            .context("tab has no rendered frame to print")?;
        let (download_id, path, via_dvc) = if self.downloads.available().is_ok() {
            let (id, path) = self.downloads.begin_print(title)?;
            (id, path, false)
        } else if self.dvc_downloads.available() {
            let (id, path) = self.dvc_downloads.begin_print(title)?;
            (id, path, true)
        } else {
            let (id, path) = self.downloads.begin_print(title)?;
            (id, path, false)
        };
        let mut file = File::create(&path)?;
        write_rgba_pages_pdf(&[(w, h, &rgba)], title, &mut file)?;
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
        let ok = if let Some((w, h, rgba)) = self.capture_tab_rgba(tab) {
            File::create(&path)
                .and_then(|mut f| write_rgba_pages_pdf(&[(w, h, &rgba)], &title, &mut f))
                .is_ok()
        } else {
            false
        };
        self.events.borrow_mut().push_back(Event::PrinterPdf {
            device,
            title,
            path,
            ok,
        });
        Ok(())
    }

    pub fn set_location(&mut self, _location: Option<LocationFix>) -> anyhow::Result<()> {
        Ok(())
    }

    pub fn set_session_view(&mut self, view: SessionViewConfig) -> anyhow::Result<()> {
        self.session_view = view;
        for entry in self.tabs.borrow_mut().values_mut() {
            entry.painted_generation = None;
            self.push_viewport(entry);
        }
        Ok(())
    }

    pub fn set_client_browser_handoff(&self, enabled: bool) {
        self.client_browser_handoff.set(enabled);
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
        let overrides = self.site_permission_overrides.borrow();
        let mut origins = BTreeSet::new();
        if !origin_filter.is_empty() {
            if let Some(canonical) = crate::origin::OriginPolicy::canonicalize(origin_filter) {
                origins.insert(canonical);
            }
        } else {
            for allowed in self
                .permissions
                .media
                .origins()
                .iter()
                .chain(self.permissions.location.origins())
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
            if self.permissions.media.allows(&origin) {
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
            if self.permissions.location.allows(&origin) {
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
                if self.permissions.media.allows(&canonical) || !self.permissions.prompt_media {
                    return false;
                }
            }
            NowBrowserPermission::LOCATION => {
                if self.permissions.location.allows(&canonical) || !self.permissions.prompt_location {
                    return false;
                }
            }
            NowBrowserPermission::NOTIFICATIONS
            | NowBrowserPermission::AUTOMATIC_DOWNLOADS
            | NowBrowserPermission::STORAGE_ACCESS => {}
            _ => return false,
        }
        let mut overrides = self.site_permission_overrides.borrow_mut();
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
        for entry in self.tabs.borrow_mut().values_mut() {
            self.push_viewport(entry);
        }
    }

    pub fn set_reduced_motion(&mut self, _reduce: Option<bool>) {}

    pub fn set_contrast(&mut self, _contrast: Option<now_browser_pdu::NowBrowserContrast>) {}

    pub fn set_accept_languages(&mut self, languages: Option<&str>) {
        net::set_accept_language(languages.map(ToOwned::to_owned));
    }

    pub fn eval_js(&self, tab: i32, expression: &str) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.commands.push(WorkerCommand::Eval(expression.to_owned()));
        }
    }

    pub fn eval_cred_js(&self, _tab: i32, _expression: &str) {}

    pub fn set_idle_override(&self, _is_user_active: bool, _is_screen_unlocked: bool) {}

    pub fn ime_commit_text(&self, tab: i32, text: &str) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.commands.push(WorkerCommand::Text(text.to_owned()));
        }
    }

    pub fn ime_set_composition(
        &self,
        _tab: i32,
        _text: &str,
        _cursor: u32,
        _spans: &[now_browser_pdu::NowBrowserCompositionSpan],
        _cancel: bool,
    ) {
    }

    pub fn reset_session_overrides(&mut self) -> anyhow::Result<()> {
        self.color_scheme_dark = None;
        net::set_accept_language(None);
        self.site_permission_overrides.borrow_mut().clear();
        Ok(())
    }

    pub fn adjust_zoom(&self, tab: i32, delta: i8) {
        let mut tabs = self.tabs.borrow_mut();
        let Some(entry) = tabs.get_mut(&tab) else {
            return;
        };
        entry.user_zoom = match delta {
            0 => 0.0,
            d => (entry.user_zoom + f64::from(d) * 0.5).clamp(-5.0, 5.0),
        };
        entry.painted_generation = None;
        self.push_viewport(entry);
    }

    pub fn refresh_tab_zoom(&self, tab: i32) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            self.push_viewport(entry);
        }
    }

    pub fn note_url(&self, tab: i32, url: &str) {
        let mut tabs = self.tabs.borrow_mut();
        let Some(entry) = tabs.get_mut(&tab) else {
            return;
        };
        let next = http_origin_of(url).unwrap_or_default();
        let crossed = !entry.origin.is_empty() && !next.is_empty() && entry.origin != next;
        if !next.is_empty() {
            entry.origin = next;
        }
        if crossed && entry.user_zoom.abs() > 1e-4 {
            entry.user_zoom = 0.0;
            entry.painted_generation = None;
            self.push_viewport(entry);
        }
    }

    pub fn set_zoom_percent(&self, tab: i32, percent: u32) {
        let mut tabs = self.tabs.borrow_mut();
        let Some(entry) = tabs.get_mut(&tab) else {
            return;
        };
        entry.user_zoom = zoom_level(percent);
        entry.painted_generation = None;
        self.push_viewport(entry);
    }

    pub fn set_muted(&self, tab: i32, muted: bool) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.muted.store(muted, Ordering::Relaxed);
            if muted {
                self.sound.remove_tab(tab);
            }
        }
    }

    pub fn exit_fullscreen(&self, _tab: i32) {}

    pub fn edit(&self, tab: i32, edit: Edit) {
        if let Some(entry) = self.tabs.borrow().get(&tab) {
            entry.commands.push(WorkerCommand::Edit(edit));
        }
    }

    pub fn tab_info(&self, tab: i32) -> TabInfo {
        let tabs = self.tabs.borrow();
        let Some(entry) = tabs.get(&tab) else {
            return TabInfo::default();
        };
        let muted = entry.muted.load(Ordering::Relaxed);
        let audible = self.sound.is_enabled() && entry.audible.load(Ordering::Relaxed) > 0 && !muted;
        TabInfo {
            zoom_percent: zoom_percent(entry.user_zoom),
            audible,
            muted,
            ssl: entry.ssl.clone(),
        }
    }

    pub fn refresh_security(&self, tab: i32) {
        if let Some(entry) = self.tabs.borrow_mut().get_mut(&tab) {
            entry.ssl = Some(ssl_info_for_url(&entry.url));
        }
    }

    pub fn download_status(&self) -> String {
        self.downloads.status()
    }

    pub fn browser_id(&self, tab: i32) -> Option<i32> {
        self.tabs.borrow().contains_key(&tab).then_some(tab)
    }

    pub fn uses_cef_runtime(&self) -> bool {
        false
    }

    pub fn in_memory_clipboard(&self) -> Option<InMemoryClipboard> {
        Some(self.clipboard.clone())
    }

    pub fn recycle(&self, mut buffer: Vec<u8>) {
        buffer.clear();
        let mut buffers = self.buffers.borrow_mut();
        if buffers.len() < 4 {
            buffers.push(buffer);
        }
    }

    pub fn poll(&mut self) -> anyhow::Result<Vec<Event>> {
        let (target_w, target_h) = self.size.get();
        let generation = self.generation.get();
        let active_tab = self.active_tab.get();
        let handoff = self.client_browser_handoff.get();

        let mut tabs = self.tabs.borrow_mut();
        let mut out_events = self.events.borrow_mut();

        for (&tab_id, entry) in tabs.iter_mut() {
            let (drained_events, frame_rgba) = {
                let Ok(mut mb) = entry.mailbox.lock() else {
                    continue;
                };
                let evs: Vec<WorkerEvent> = mb.events.drain(..).collect();
                let mut frame = mb.latest_frame.take();
                if frame.is_none()
                    && let Some(video) = mb.video.as_mut()
                    && let Some((lw, lh, prev_rgba)) = entry.last_rgba.as_ref()
                    && let Some(refreshed) = video.refresh(prev_rgba)
                {
                    frame = Some(RenderedFrame {
                        width: *lw,
                        height: *lh,
                        rgba: refreshed,
                    });
                }
                (evs, frame)
            };

            for ev in drained_events {
                match ev {
                    WorkerEvent::Url(url) => {
                        entry.url = url.clone();
                        entry.ssl = Some(ssl_info_for_url(&url));
                        out_events.push_back(Event::Url(tab_id, url));
                    }
                    WorkerEvent::Title(title) => {
                        out_events.push_back(Event::Title(tab_id, title));
                    }
                    WorkerEvent::DocumentCommit => {
                        out_events.push_back(Event::DocumentCommit(tab_id));
                    }
                    WorkerEvent::Loading {
                        loading,
                        can_back,
                        can_forward,
                    } => {
                        out_events.push_back(Event::Loading(tab_id, loading, can_back, can_forward));
                    }
                    WorkerEvent::LoadProgress(p) => {
                        out_events.push_back(Event::LoadProgress(tab_id, p));
                    }
                    WorkerEvent::History { index, entries } => {
                        entry.history_index = index;
                        entry.history = entries;
                    }
                    WorkerEvent::Favicon { width, height, png } => {
                        out_events.push_back(Event::Favicon {
                            tab: tab_id,
                            width,
                            height,
                            png,
                        });
                    }
                    WorkerEvent::StatusText(text) => {
                        out_events.push_back(Event::StatusText(tab_id, text));
                    }
                    WorkerEvent::Cursor(shape) => {
                        out_events.push_back(Event::Cursor(tab_id, shape));
                    }
                    WorkerEvent::Open(url) => {
                        out_events.push_back(Event::Open(url));
                    }
                    WorkerEvent::ExternalProtocol(url) => {
                        out_events.push_back(Event::ExternalProtocol { tab: tab_id, url });
                    }
                    WorkerEvent::CopyText(text) => {
                        out_events.push_back(Event::CopyText(text));
                    }
                    WorkerEvent::Found(found) => {
                        out_events.push_back(Event::Found(tab_id, found));
                    }
                    WorkerEvent::ContextMenuAt {
                        x,
                        y,
                        link_url,
                        image_url,
                        editable,
                        has_selection,
                        can_back,
                        can_forward,
                    } => {
                        let items = build_context_menu_items(
                            link_url.as_deref(),
                            image_url.as_deref(),
                            editable,
                            has_selection,
                            can_back,
                            can_forward,
                            handoff,
                        );
                        let menu_id = self.next_menu_id.get().wrapping_add(1).max(1);
                        self.next_menu_id.set(menu_id);
                        self.context_menus.borrow_mut().insert(
                            menu_id,
                            OpenContextMenu {
                                tab: tab_id,
                                link_url,
                                image_url,
                            },
                        );
                        out_events.push_back(Event::ContextMenu(crate::chrome::ContextMenuRequest {
                            id: menu_id,
                            tab: tab_id,
                            x,
                            y,
                            items,
                        }));
                    }
                    WorkerEvent::ScriptPrompt(reply) => {
                        if let Some(old_id) = entry.script_prompt_id.take() {
                            self.script_prompts.borrow_mut().remove(&old_id);
                            out_events.push_back(Event::PromptGone(old_id));
                        }
                        if let Some(reply) = reply {
                            let id = self.next_prompt_id.get().wrapping_add(1).max(1);
                            self.next_prompt_id.set(id);
                            entry.script_prompt_id = Some(id);
                            self.script_prompts.borrow_mut().insert(id, reply);
                            out_events.push_back(Event::Prompt(crate::prompt::Request {
                                id,
                                tab: tab_id,
                                origin: origin_of(&entry.url),
                                kind: crate::prompt::Kind::Confirm {
                                    message: "A script on this page is slowing it down. Stop it?".to_owned(),
                                },
                            }));
                        }
                    }
                    WorkerEvent::Crashed(reason) => {
                        out_events.push_back(Event::Crashed(tab_id));
                        out_events.push_back(Event::Error(tab_id, reason));
                    }
                }
            }

            if let Some(frame) = frame_rgba {
                entry.last_rgba = Some((frame.width, frame.height, frame.rgba.clone()));
                if active_tab == Some(tab_id) {
                    let rw = u32::from(target_w.max(1));
                    let rh = u32::from(target_h.max(1));
                    let full_len = (rw as usize) * (rh as usize) * 4;
                    let mut full_bgra = self.buffers.borrow_mut().pop().unwrap_or_default();
                    blit_rgba_to_bgra(
                        &frame.rgba,
                        frame.width as usize,
                        frame.height as usize,
                        rw as usize,
                        rh as usize,
                        &mut full_bgra,
                    );

                    let force_full = entry.painted_generation != Some((generation, target_w, target_h))
                        || entry.prev_bgra.len() != full_len;
                    let paint = if force_full {
                        entry.prev_bgra.clear();
                        entry.prev_bgra.extend_from_slice(&full_bgra);
                        entry.painted_generation = Some((generation, target_w, target_h));
                        Some((
                            vec![crate::damage::Rect {
                                x: 0,
                                y: 0,
                                width: rw,
                                height: rh,
                            }],
                            full_bgra,
                        ))
                    } else if let Some(dirty) =
                        diff_bgra_bounds(&entry.prev_bgra, &full_bgra, rw as usize, rh as usize)
                    {
                        let mut sub = Vec::with_capacity((dirty.width as usize) * (dirty.height as usize) * 4);
                        let stride = (rw as usize) * 4;
                        for row in dirty.y..dirty.y + dirty.height {
                            let start = (row as usize) * stride + (dirty.x as usize) * 4;
                            let end = start + (dirty.width as usize) * 4;
                            sub.extend_from_slice(&full_bgra[start..end]);
                            entry.prev_bgra[start..end].copy_from_slice(&full_bgra[start..end]);
                        }
                        self.recycle(full_bgra);
                        Some((vec![dirty], sub))
                    } else {
                        self.recycle(full_bgra);
                        None
                    };

                    if let Some((rects, pixels)) = paint {
                        crate::stats::paint(rects.iter().map(|r| u64::from(r.width) * u64::from(r.height)).sum());
                        out_events.push_back(Event::Paint {
                            tab: tab_id,
                            popup: false,
                            generation,
                            width: target_w,
                            height: target_h,
                            rects,
                            pixels,
                        });
                    }
                }
            }
        }

        Ok(out_events.drain(..).collect())
    }

    pub fn shutdown(self) -> anyhow::Result<()> {
        net::set_proxy(None, None);
        net::set_accept_language(None);
        self.tabs.borrow_mut().clear();
        let _ = self.save_downloads.limit;
        Ok(())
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

fn build_context_menu_items(
    link_url: Option<&str>,
    image_url: Option<&str>,
    editable: bool,
    has_selection: bool,
    can_back: bool,
    can_forward: bool,
    client_browser_handoff: bool,
) -> Vec<crate::chrome::ContextMenuItem> {
    let mut items = Vec::new();
    if let Some(link) = link_url
        && allowed_url(link)
    {
        push_menu_item(&mut items, MENU_OPEN_LINK_NEW_TAB, "Open link in new tab", true, false);
        if client_browser_handoff && (link.starts_with("http://") || link.starts_with("https://")) {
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
    if let Some(img) = image_url
        && allowed_url(img)
    {
        let sep = !items.is_empty();
        push_menu_item(&mut items, MENU_OPEN_IMAGE_NEW_TAB, "Open image in new tab", true, sep);
        push_menu_item(&mut items, MENU_COPY_IMAGE_URL, "Copy image address", true, false);
    }
    if editable || has_selection {
        let sep = !items.is_empty();
        let mut added = false;
        if editable {
            push_menu_item(&mut items, MENU_CUT, "Cut", true, sep);
            added = true;
        }
        push_menu_item(&mut items, MENU_COPY, "Copy", true, sep && !added);
        if editable {
            push_menu_item(&mut items, MENU_PASTE, "Paste", true, false);
        }
        push_menu_item(&mut items, MENU_SELECT_ALL, "Select all", true, false);
    }
    let sep = !items.is_empty();
    push_menu_item(&mut items, MENU_BACK, "Back", can_back, sep);
    push_menu_item(&mut items, MENU_FORWARD, "Forward", can_forward, false);
    push_menu_item(&mut items, MENU_RELOAD, "Reload", true, false);
    push_menu_item(&mut items, MENU_PRINT, "Print…", true, true);
    items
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

/// Converts a top-down straight-alpha RGBA8 frame into a target `(dst_w, dst_h)` opaque BGRA buffer,
/// clipping or padding with white if the engine frame size lags a recent resize by one frame.
fn blit_rgba_to_bgra(src: &[u8], src_w: usize, src_h: usize, dst_w: usize, dst_h: usize, out: &mut Vec<u8>) {
    let dst_len = dst_w.saturating_mul(dst_h).saturating_mul(4);
    out.clear();
    out.resize(dst_len, 255);
    let copy_w = src_w.min(dst_w);
    let copy_h = src_h.min(dst_h);
    let src_stride = src_w * 4;
    let dst_stride = dst_w * 4;
    for y in 0..copy_h {
        let srow = &src[y * src_stride..y * src_stride + copy_w * 4];
        let drow = &mut out[y * dst_stride..y * dst_stride + copy_w * 4];
        for (sp, dp) in srow.as_chunks::<4>().0.iter().zip(drow.as_chunks_mut::<4>().0.iter_mut()) {
            dp[0] = sp[2];
            dp[1] = sp[1];
            dp[2] = sp[0];
            dp[3] = 255;
        }
    }
}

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

fn to_untitled_key_input(modifiers: InputModifiers, location: KeyLocation, action: KeyAction) -> UntitledKeyInput {
    let loc = match location {
        KeyLocation::Standard => 0,
        KeyLocation::Left => 1,
        KeyLocation::Right => 2,
        KeyLocation::Numpad => 3,
    };
    UntitledKeyInput {
        action,
        location: loc,
        repeat: false,
        shift: modifiers.shift,
        ctrl: modifiers.ctrl || modifiers.alt_graph,
        alt: modifiers.alt || modifiers.alt_graph,
        meta: modifiers.meta,
    }
}

fn dom_key_and_code(down: &KeyDown, scancode: Scancode) -> (String, String, bool) {
    let tab_key = down.virtual_key == 0x09;
    let key = if let Some(named) = dom_named_key(down.virtual_key) {
        named.to_owned()
    } else {
        match down.key {
            KeyValue::Text(s) => s.chars().collect(),
            KeyValue::Dead(_) => "Dead".to_owned(),
            KeyValue::None => "Unidentified".to_owned(),
        }
    };
    let code = match scancode.usb_usage() {
        Some(0x07_0028) => "Enter",
        Some(0x07_0029) => "Escape",
        Some(0x07_002A) => "Backspace",
        Some(0x07_002B) => "Tab",
        Some(0x07_002C) => "Space",
        Some(0x07_004A) => "Home",
        Some(0x07_004B) => "PageUp",
        Some(0x07_004C) => "Delete",
        Some(0x07_004D) => "End",
        Some(0x07_004E) => "PageDown",
        Some(0x07_004F) => "ArrowRight",
        Some(0x07_0050) => "ArrowLeft",
        Some(0x07_0051) => "ArrowDown",
        Some(0x07_0052) => "ArrowUp",
        _ => "",
    }
    .to_owned();
    (key, code, tab_key)
}

fn dom_named_key(vk: u8) -> Option<&'static str> {
    Some(match vk {
        0x08 => "Backspace",
        0x09 => "Tab",
        0x0C => "Clear",
        0x0D => "Enter",
        0x10 => "Shift",
        0x11 => "Control",
        0x12 => "Alt",
        0x13 => "Pause",
        0x14 => "CapsLock",
        0x1B => "Escape",
        0x21 => "PageUp",
        0x22 => "PageDown",
        0x23 => "End",
        0x24 => "Home",
        0x25 => "ArrowLeft",
        0x26 => "ArrowUp",
        0x27 => "ArrowRight",
        0x28 => "ArrowDown",
        0x2D => "Insert",
        0x2E => "Delete",
        0x5B | 0x5C => "Meta",
        0x5D => "ContextMenu",
        0x70 => "F1",
        0x71 => "F2",
        0x72 => "F3",
        0x73 => "F4",
        0x74 => "F5",
        0x75 => "F6",
        0x76 => "F7",
        0x77 => "F8",
        0x78 => "F9",
        0x79 => "F10",
        0x7A => "F11",
        0x7B => "F12",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blit_rgba_to_bgra_swaps_channels_and_pads_resize_mismatch() {
        let rgba = vec![10, 20, 30, 128, 40, 50, 60, 255]; // 2x1
        let mut bgra = Vec::new();
        blit_rgba_to_bgra(&rgba, 2, 1, 3, 2, &mut bgra);
        assert_eq!(bgra.len(), 3 * 2 * 4);
        assert_eq!(&bgra[0..4], &[30, 20, 10, 255]);
        assert_eq!(&bgra[4..8], &[60, 50, 40, 255]);
        // Padded column & row are opaque white.
        assert_eq!(&bgra[8..12], &[255, 255, 255, 255]);
        assert_eq!(&bgra[12..16], &[255, 255, 255, 255]);
    }

    #[test]
    fn diff_bgra_bounds_finds_changed_region() {
        let prev = vec![0u8; 4 * 4 * 4];
        let mut curr = prev.clone();
        curr[(4 + 1) * 4] = 99;
        curr[(3 * 4 + 2) * 4 + 2] = 77;
        let rect = diff_bgra_bounds(&prev, &curr, 4, 4).expect("dirty rect");
        assert_eq!(
            rect,
            crate::damage::Rect {
                x: 1,
                y: 1,
                width: 2,
                height: 3,
            }
        );
        assert!(diff_bgra_bounds(&prev, &prev, 4, 4).is_none());
    }

    #[test]
    fn tab_history_navigates_and_branches_cleanly() {
        let mut history = TabHistory::default();
        history.push("https://a.test/".to_owned());
        history.push("https://b.test/".to_owned());
        history.push("https://c.test/".to_owned());
        assert!(history.can_back());
        assert!(!history.can_forward());
        assert_eq!(history.move_by(-2).unwrap().url, "https://a.test/");
        assert!(!history.can_back());
        assert!(history.can_forward());
        assert_eq!(history.move_by(1).unwrap().url, "https://b.test/");
        history.push("https://d.test/".to_owned());
        assert!(!history.can_forward());
        let (idx, entries) = history.snapshot();
        assert_eq!(idx, 2);
        assert_eq!(entries.len(), 3);
    }
}
