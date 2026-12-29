//! The tab strip and toolbar this window draws when the server leaves them to it: the shared
//! `devolutions-browser-chrome` toolbar, fed with the tab states the server sends, turning what the user does into tab
//! commands.
//!
//! The chrome is drawn in memory and shown as a layer of the window's pixel surface, above the remote desktop, which
//! is then only the page.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use devolutions_browser_chrome::{
    AddressKey, BLANK_PAGE, HistoryButton, Hit, Key, Modifiers, Page, PixelRect, SPINNER_STEPS, Security, TAB_SLOTS,
    TabAudio, TabState, Theme, Toolbar, ToolbarCommand, strip_title,
};
use now_browser_pdu::{
    NowBrowserSecurity, NowBrowserTabChanged, NowBrowserTabCommand as Command, NowBrowserTabCommandMsg,
    NowBrowserTabFlags, NowBrowserTabStateMsg,
};

use crate::favicons::FaviconCache;

/// How long each step of the loading indicators shows, as the server's chrome draws them.
const SPINNER_STEP: Duration = Duration::from_millis(50);
/// Chrome's standard zoom ladder (percentages).
const ZOOM_LEVELS: &[u32] = &[
    25, 33, 50, 67, 75, 80, 90, 100, 110, 125, 150, 175, 200, 250, 300, 400, 500,
];
/// How many recently closed tab URLs are remembered for `Ctrl+Shift+T`.
const MAX_CLOSED_TABS: usize = 20;

/// Who draws the chrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The session has not said yet; the window shows its chrome, expecting the server to agree.
    Waiting,
    /// The server agreed: the window draws the chrome.
    Client,
    /// The server draws its chrome in the remote desktop, which fills the window.
    Server,
}

/// Shell-level display state shown by the toolbar alongside the active tab's state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellState {
    pub show_home: bool,
    pub bookmarked: bool,
    pub show_downloads: bool,
    pub downloads_active: bool,
    pub show_profile: bool,
    /// Optional custom URL opened by `+` / `Ctrl+T` when configured in settings.
    pub new_tab_url: Option<String>,
}

/// High-level browser actions triggered by toolbar buttons or keyboard shortcuts for the window to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChromeAction {
    /// Navigate the active tab (or open a new tab on `Alt+Enter`) with raw omnibox input.
    SubmitAddress { text: String, new_tab: bool },
    /// Close the browser window (triggered when closing the last open tab).
    CloseWindow,
    /// Navigate to the configured homepage.
    GoHome,
    /// Bookmark or unbookmark the active tab.
    ToggleBookmark,
    /// Toggle the downloads overlay panel.
    ToggleDownloads,
    /// Open the profiles switcher/manager panel.
    OpenProfiles,
    /// Open the main browser menu flyout.
    OpenMenu,
    /// Open the settings panel (`Ctrl+,`).
    OpenSettings,
    /// Open the browsing history panel (`Ctrl+H`).
    OpenHistory,
    /// Open the bookmarks manager panel (`Ctrl+Shift+O`).
    OpenBookmarksManager,
    /// Toggle visibility of the bookmarks bar (`Ctrl+Shift+B`).
    ToggleBookmarksBar,
    /// Open the clear browsing data dialog (`Ctrl+Shift+Delete`).
    OpenClearData,
    /// Toggle browser-level fullscreen (`F11`).
    ToggleFullscreen,
    /// Open another browser window on the current profile (`Ctrl+N`).
    NewWindow,
    /// Open a new ephemeral guest window (`Ctrl+Shift+N`).
    NewGuestWindow,
    /// Move the omnibox suggestion highlight (`-1` up, `+1` down).
    OmniboxMove(i32),
    /// The address bar text or focus changed; refresh omnibox suggestions.
    OmniboxChanged,
}

/// What the window does with a key.
#[derive(Debug, PartialEq)]
pub enum KeyOutcome {
    /// The remote page gets it.
    Page,
    /// Keep the key away from the page, but let the platform generate text input for the address field.
    TextInput,
    /// The chrome took it; it may have produced server commands and/or window actions.
    Chrome {
        commands: Vec<NowBrowserTabCommandMsg>,
        actions: Vec<ChromeAction>,
    },
    /// The chrome took it and asks to copy `text` to the clipboard.
    Copy(String),
    /// The chrome took it and asks for the clipboard's text, for [`Chrome::paste`].
    Paste,
}

/// Commands and shell actions produced by a pointer interaction on the chrome.
#[derive(Debug, Default, PartialEq)]
pub struct PointerResult {
    pub commands: Vec<NowBrowserTabCommandMsg>,
    pub actions: Vec<ChromeAction>,
}

/// The window's chrome.
pub struct Chrome {
    toolbar: Toolbar,
    mode: Mode,
    /// Every tab's latest state, by tab.
    tabs: BTreeMap<u32, NowBrowserTabStateMsg>,
    /// Recently closed tab URLs, most recent last, for `Ctrl+Shift+T`.
    closed_tabs: Vec<String>,
    /// The tabs the window knew when the user asked for a new one, whose address field then takes focus.
    awaiting: Option<Vec<u32>>,
    started: Instant,
    spinner: u32,
    /// The toolbar's width in device pixels.
    width: u32,
    /// The toolbar's pixels, BGRA rows.
    pixels: Vec<u8>,
    /// The user clicked the lock or information icon, which the window answers with the site's connection.
    site_info: bool,
    /// A page is fullscreen, which hides the chrome.
    fullscreen: bool,
    /// Shell buttons state (home, bookmark star, downloads badge, profile pill).
    shell: ShellState,
    /// Deterministic per-domain monogram favicons for tabs.
    favicons: FaviconCache,
}

/// Snapshot of a single open tab in strip order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabSnapshot {
    pub id: u32,
    pub url: String,
    pub title: String,
    pub active: bool,
    pub pinned: bool,
    pub muted: bool,
}

/// What a tab's menu offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabMenu {
    pub tab: u32,
    pub muted: bool,
    pub pinned: bool,
    pub others: Vec<u32>,
    pub to_right: Vec<u32>,
    pub can_reopen: bool,
}

/// An entry of a tab's menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabMenuEntry {
    Reload,
    Duplicate,
    /// Pin, or unpin a pinned tab.
    TogglePin,
    /// Mute, or unmute a muted tab.
    ToggleMute,
    Close,
    CloseOthers,
    CloseRight,
    ReopenClosed,
}

impl TabMenuEntry {
    /// The entry's label in the menu of a tab given its muted and pinned states.
    pub fn label(self, muted: bool, pinned: bool) -> &'static str {
        match self {
            Self::Reload => "Reload",
            Self::Duplicate => "Duplicate",
            Self::TogglePin if pinned => "Unpin tab",
            Self::TogglePin => "Pin tab",
            Self::ToggleMute if muted => "Unmute tab",
            Self::ToggleMute => "Mute tab",
            Self::Close => "Close tab",
            Self::CloseOthers => "Close other tabs",
            Self::CloseRight => "Close tabs to the right",
            Self::ReopenClosed => "Reopen closed tab",
        }
    }
}

impl TabMenu {
    /// Entries applicable to this tab in display order.
    pub fn entries(&self) -> Vec<TabMenuEntry> {
        let mut items = vec![
            TabMenuEntry::Reload,
            TabMenuEntry::Duplicate,
            TabMenuEntry::TogglePin,
            TabMenuEntry::ToggleMute,
            TabMenuEntry::Close,
        ];
        if !self.others.is_empty() {
            items.push(TabMenuEntry::CloseOthers);
        }
        if !self.to_right.is_empty() {
            items.push(TabMenuEntry::CloseRight);
        }
        if self.can_reopen {
            items.push(TabMenuEntry::ReopenClosed);
        }
        items
    }
}

impl Chrome {
    /// A chrome `width` device pixels wide at `scale`.
    pub fn new(width: u32, scale: f64) -> anyhow::Result<Self> {
        let width = width.max(1);
        let toolbar = Toolbar::new(width, scale)?;
        let mut chrome = Self {
            width,
            pixels: Vec::new(),
            site_info: false,
            fullscreen: false,
            toolbar,
            mode: Mode::Waiting,
            tabs: BTreeMap::new(),
            closed_tabs: Vec::new(),
            awaiting: None,
            started: Instant::now(),
            spinner: 0,
            shell: ShellState::default(),
            favicons: FaviconCache::default(),
        };
        chrome.allocate();
        chrome.sync();
        Ok(chrome)
    }

    /// Updates shell-level toolbar state (home button, bookmark star, downloads badge, profile label).
    pub fn set_shell(&mut self, shell: ShellState) {
        if self.shell != shell {
            self.shell = shell;
            self.sync();
        }
    }

    /// Switches the toolbar's light/dark theme.
    pub fn set_theme(&mut self, theme: Theme) {
        self.toolbar.set_theme(theme);
    }

    /// Reserves `inset` DIPs on the right of the tab strip for window caption buttons.
    pub fn set_caption_inset(&mut self, inset: f64) {
        self.toolbar.set_caption_inset(inset);
    }

    /// Stores a decoded server-sent PNG favicon under `image_id` and refreshes the tab strip.
    pub fn put_favicon_image(&mut self, image_id: u32, png: &[u8]) {
        if self.favicons.put_image(image_id, png) {
            self.sync();
        }
    }

    /// Evicts a cached server-sent favicon and refreshes the tab strip.
    pub fn delete_favicon_image(&mut self, image_id: u32) {
        self.favicons.delete_image(image_id);
        self.sync();
    }

    /// Clears all server-sent favicons (e.g. on channel close or resync) and refreshes the tab strip.
    pub fn clear_favicon_images(&mut self) {
        self.favicons.clear_images();
        self.sync();
    }

    fn allocate(&mut self) {
        let (width, height) = self.size();
        self.pixels = vec![0; usize::try_from(u64::from(width) * u64::from(height) * 4).expect("fits memory")];
        self.toolbar.invalidate();
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Whether the window shows the chrome.
    pub fn shown(&self) -> bool {
        self.mode != Mode::Server && !self.fullscreen
    }

    /// Hides the chrome while a page is fullscreen; returns whether the window shows it differently.
    pub fn set_fullscreen(&mut self, fullscreen: bool) -> bool {
        let shown = self.shown();
        self.fullscreen = fullscreen;
        if !self.shown() {
            self.blur();
        }
        shown != self.shown()
    }

    /// Changes who draws the chrome; returns whether the window shows it differently.
    pub fn set_mode(&mut self, mode: Mode) -> bool {
        let shown = self.shown();
        self.mode = mode;
        if !self.shown() {
            self.blur();
        }
        shown != self.shown()
    }

    /// The chrome's size in device pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.toolbar.height())
    }

    /// The rows the chrome takes from the window, in device pixels; 0 while the server draws it.
    pub fn height(&self) -> u32 {
        if self.shown() { self.toolbar.height() } else { 0 }
    }

    /// Lays the chrome out `width` device pixels wide at `scale`.
    pub fn resize(&mut self, width: u32, scale: f64) {
        let width = width.max(1);
        if (width, scale) == (self.width, self.toolbar.scale()) {
            return;
        }
        self.width = width;
        self.toolbar.resize(width, scale);
        self.allocate();
        self.toolbar.refresh();
    }

    /// The whole chrome, BGRA rows of `size().0 * 4` bytes.
    pub fn snapshot(&mut self) -> &[u8] {
        let stride = self.size().0 as usize * 4;
        self.toolbar.snapshot(&mut self.pixels, stride);
        &self.pixels
    }

    /// Draws what changed, and returns each changed rectangle with its pixels, tightly packed.
    pub fn render(&mut self) -> Vec<(PixelRect, Vec<u8>)> {
        let stride = self.size().0 as usize * 4;
        let rects = self.toolbar.render(&mut self.pixels, stride);
        rects
            .into_iter()
            .map(|rect| {
                let row = rect.width as usize * 4;
                let mut pixels = Vec::with_capacity(row * rect.height as usize);
                for y in rect.y..rect.y + rect.height {
                    let start = y as usize * stride + rect.x as usize * 4;
                    pixels.extend_from_slice(&self.pixels[start..start + row]);
                }
                (rect, pixels)
            })
            .collect()
    }

    /// Steps the loading indicators; returns whether that changed the chrome.
    pub fn animate(&mut self) -> bool {
        if !self
            .tabs
            .values()
            .any(|tab| tab.state.contains(NowBrowserTabFlags::LOADING))
        {
            return false;
        }
        let step =
            u32::try_from(self.started.elapsed().as_millis() / SPINNER_STEP.as_millis() % u128::from(SPINNER_STEPS))
                .expect("below the step count");
        if step == self.spinner {
            return false;
        }
        self.spinner = step;
        self.sync();
        true
    }

    /// Whether the chrome changes on its own: loading indicators, or the toolbar's own timers.
    pub fn animating(&self) -> bool {
        self.shown()
            && (self
                .tabs
                .values()
                .any(|tab| tab.state.contains(NowBrowserTabFlags::LOADING))
                || devolutions_browser_chrome::next_wakeup().is_some())
    }

    /// The tabs in strip order.
    fn ordered(&self) -> Vec<&NowBrowserTabStateMsg> {
        let mut tabs: Vec<_> = self.tabs.values().collect();
        tabs.sort_by_key(|tab| (tab.index, tab.context.tab_id));
        tabs
    }

    fn active(&self) -> Option<&NowBrowserTabStateMsg> {
        self.tabs
            .values()
            .find(|tab| tab.state.contains(NowBrowserTabFlags::ACTIVE))
    }

    /// Whether the server named tab `id`.
    pub fn knows_tab(&self, id: u32) -> bool {
        self.tabs.contains_key(&id)
    }

    /// The active tab's identifier, once the server named one.
    pub fn active_tab(&self) -> Option<u32> {
        self.active().map(|tab| tab.context.tab_id)
    }

    /// The active tab's current document identifier, or `0` if none.
    pub fn active_document_id(&self) -> u32 {
        self.active().map_or(0, |tab| tab.context.document_id)
    }

    /// The active tab's title, for the window's.
    pub fn title(&self) -> Option<&str> {
        self.active()
            .map(|tab| strip_title(&tab.title, &tab.url))
            .filter(|title| !title.is_empty())
    }

    /// The active tab's non-blank URL, if any.
    pub fn active_url(&self) -> Option<&str> {
        self.active()
            .map(|tab| tab.url.as_str())
            .filter(|url| !url.is_empty() && *url != BLANK_PAGE)
    }

    /// Whether the active tab is currently on the blank / built-in New Tab Page.
    pub fn active_is_blank(&self) -> bool {
        self.active()
            .is_some_and(|tab| tab.url.is_empty() || tab.url == BLANK_PAGE)
    }

    /// Whether the active tab's renderer process has crashed.
    pub fn active_crashed(&self) -> bool {
        self.active()
            .is_some_and(|tab| tab.state.contains(NowBrowserTabFlags::CRASHED))
    }

    /// Number of currently open tabs.
    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// The active tab's current zoom percentage (100 when unset).
    pub fn active_zoom(&self) -> u32 {
        match self.active().map_or(0, |tab| tab.zoom_percent) {
            0 => 100,
            z => z,
        }
    }

    /// URL currently loaded in tab `id`, if known.
    pub fn tab_url(&self, id: u32) -> Option<&str> {
        self.tabs.get(&id).map(|tab| tab.url.as_str())
    }

    /// Zoom percentage currently reported for tab `id` (100 when unset).
    pub fn tab_zoom(&self, id: u32) -> u32 {
        match self.tabs.get(&id).map_or(0, |tab| tab.zoom_percent) {
            0 => 100,
            z => z,
        }
    }

    /// The current address bar text (either typed by the user or the active tab's URL).
    pub fn address_text(&self) -> &str {
        self.toolbar.address().text()
    }

    /// The currently selected substring in the address bar, if any.
    pub fn address_selected_text(&self) -> Option<String> {
        self.toolbar.address().selected_text().map(str::to_owned)
    }

    /// Cuts the current selection from the address bar and returns it.
    pub fn cut_address_selection(&mut self) -> Option<String> {
        let cut = self.toolbar.address_mut().cut_selection();
        if cut.is_some() {
            self.toolbar.refresh();
        }
        cut
    }

    /// Previews `text` inline inside the focused address bar (e.g. while stepping through omnibox suggestions).
    pub fn preview_address(&mut self, text: &str) {
        if self.toolbar.address().focused() {
            self.toolbar.address_mut().show(text);
            self.toolbar.refresh();
        }
    }

    /// Hover tooltip text for the toolbar control or tab at (`x`, `y`) device pixels.
    pub fn hover_tip(&self, x: f64, y: f64) -> Option<String> {
        self.shown().then(|| self.toolbar.hover_tip(x, y)).flatten()
    }

    /// Restores persisted recently-closed tab URLs (oldest first) for `Ctrl+Shift+T`.
    pub fn set_closed_tabs(&mut self, mut urls: Vec<String>) {
        if urls.len() > MAX_CLOSED_TABS {
            let overflow = urls.len() - MAX_CLOSED_TABS;
            urls.drain(..overflow);
        }
        self.closed_tabs = urls;
    }

    /// Recently closed tab URLs in oldest-first order.
    pub fn closed_tabs(&self) -> &[String] {
        &self.closed_tabs
    }

    /// The open tabs in strip order.
    pub fn ordered_tabs(&self) -> Vec<TabSnapshot> {
        self.ordered()
            .into_iter()
            .map(|tab| TabSnapshot {
                id: tab.context.tab_id,
                url: tab.url.clone(),
                title: strip_title(&tab.title, &tab.url).to_owned(),
                active: tab.state.contains(NowBrowserTabFlags::ACTIVE),
                pinned: tab.state.contains(NowBrowserTabFlags::PINNED),
                muted: tab.state.contains(NowBrowserTabFlags::MUTED),
            })
            .collect()
    }

    /// Command to open a new tab (optionally navigating directly to `url`).
    pub fn new_tab_command(&mut self, url: Option<String>) -> Option<NowBrowserTabCommandMsg> {
        if self.tabs.len() >= TAB_SLOTS {
            return None;
        }
        let active = self.active().map(|tab| tab.context.tab_id).unwrap_or(0);
        if url.is_none() {
            let ordered: Vec<u32> = self.ordered().iter().map(|tab| tab.context.tab_id).collect();
            self.awaiting = Some(ordered);
        }
        let msg = NowBrowserTabCommandMsg::new(active, Command::NEW_TAB);
        Some(match url {
            Some(url) if !url.is_empty() => msg.with_text(url),
            _ => msg,
        })
    }

    /// Command to navigate the active tab to `url`, or open a new tab if none is active.
    pub fn open_url_command(&mut self, url: String) -> Option<NowBrowserTabCommandMsg> {
        if url.is_empty() {
            return None;
        }
        match self.active() {
            Some(tab) => Some(NowBrowserTabCommandMsg::new(tab.context.tab_id, Command::NAVIGATE).with_text(url)),
            None => self.new_tab_command(Some(url)),
        }
    }

    /// Command to reopen the most recently closed tab (`Ctrl+Shift+T`).
    pub fn reopen_closed_tab(&mut self) -> Option<NowBrowserTabCommandMsg> {
        if self.tabs.len() >= TAB_SLOTS {
            return None;
        }
        let url = self.closed_tabs.pop()?;
        let active = self.active().map(|tab| tab.context.tab_id).unwrap_or(0);
        Some(NowBrowserTabCommandMsg::new(active, Command::NEW_TAB).with_text(url))
    }

    /// Command to step the active tab's zoom (`direction > 0` zooms in, `< 0` zooms out, `0` resets to 100%).
    pub fn zoom_step_command(&self, direction: i32) -> Option<NowBrowserTabCommandMsg> {
        let active = self.active()?;
        let value = if direction == 0 {
            0
        } else {
            next_zoom(self.active_zoom(), direction)
        };
        Some(NowBrowserTabCommandMsg::new(active.context.tab_id, Command::SET_ZOOM).with_value(value))
    }

    /// Closes tab `id`, or asks the window to close when it is the last open tab.
    pub fn close_tab(&self, id: u32) -> PointerResult {
        if self.tabs.len() <= 1 {
            PointerResult {
                commands: Vec::new(),
                actions: vec![ChromeAction::CloseWindow],
            }
        } else {
            PointerResult {
                commands: vec![NowBrowserTabCommandMsg::new(id, Command::CLOSE)],
                actions: Vec::new(),
            }
        }
    }

    /// Command and/or shell action to execute a tab context-menu item.
    pub fn execute_tab_menu(&mut self, menu: &TabMenu, entry: TabMenuEntry) -> PointerResult {
        let mut result = PointerResult::default();
        match entry {
            TabMenuEntry::Reload => result
                .commands
                .push(NowBrowserTabCommandMsg::new(menu.tab, Command::RELOAD)),
            TabMenuEntry::Duplicate => result
                .commands
                .push(NowBrowserTabCommandMsg::new(menu.tab, Command::DUPLICATE)),
            TabMenuEntry::TogglePin => result
                .commands
                .push(NowBrowserTabCommandMsg::new(menu.tab, Command::SET_PINNED).with_value(u32::from(!menu.pinned))),
            TabMenuEntry::ToggleMute => result
                .commands
                .push(NowBrowserTabCommandMsg::new(menu.tab, Command::SET_MUTED).with_value(u32::from(!menu.muted))),
            TabMenuEntry::Close => return self.close_tab(menu.tab),
            TabMenuEntry::CloseOthers => {
                result.commands.extend(
                    menu.others
                        .iter()
                        .map(|&id| NowBrowserTabCommandMsg::new(id, Command::CLOSE)),
                );
            }
            TabMenuEntry::CloseRight => {
                result.commands.extend(
                    menu.to_right
                        .iter()
                        .map(|&id| NowBrowserTabCommandMsg::new(id, Command::CLOSE)),
                );
            }
            TabMenuEntry::ReopenClosed => {
                result.commands.extend(self.reopen_closed_tab());
            }
        }
        result
    }

    /// The tab at (`x`, `y`) device pixels of the chrome, if any.
    pub fn tab_at(&self, x: f64, y: f64) -> Option<u32> {
        let index = self.toolbar.tab_at(x, y).filter(|_| self.shown())?;
        self.ordered().get(index).map(|tab| tab.context.tab_id)
    }

    /// Whether (`x`, `y`) device pixels falls on the empty tab strip background.
    pub fn on_empty_tab_strip(&self, x: f64, y: f64) -> bool {
        self.shown() && self.toolbar.on_empty_tab_strip(x, y)
    }

    fn url(&self) -> String {
        self.active()
            .map(|tab| tab.url.as_str())
            .filter(|url| *url != BLANK_PAGE)
            .unwrap_or_default()
            .to_owned()
    }

    fn page(&mut self) -> Page {
        let active = self.active().cloned();
        let url = self.url();
        let ordered: Vec<_> = self.ordered().into_iter().cloned().collect();
        let tabs = ordered
            .iter()
            .map(|tab| TabState {
                title: strip_title(&tab.title, &tab.url).to_owned(),
                loading: tab.state.contains(NowBrowserTabFlags::LOADING),
                active: tab.state.contains(NowBrowserTabFlags::ACTIVE),
                pinned: tab.state.contains(NowBrowserTabFlags::PINNED),
                favicon: self.favicons.for_tab(tab.favicon, &tab.url),
                audio: if tab.state.contains(NowBrowserTabFlags::MUTED) {
                    TabAudio::Muted
                } else if tab.state.contains(NowBrowserTabFlags::AUDIBLE) {
                    TabAudio::Playing
                } else {
                    TabAudio::Silent
                },
            })
            .collect();
        Page {
            tabs,
            can_add_tab: self.tabs.len() < TAB_SLOTS,
            navigable: active.is_some(),
            can_go_back: Some(
                active
                    .as_ref()
                    .is_some_and(|tab| tab.state.contains(NowBrowserTabFlags::CAN_GO_BACK)),
            ),
            can_go_forward: Some(
                active
                    .as_ref()
                    .is_some_and(|tab| tab.state.contains(NowBrowserTabFlags::CAN_GO_FORWARD)),
            ),
            loading: active
                .as_ref()
                .is_some_and(|tab| tab.state.contains(NowBrowserTabFlags::LOADING)),
            show_home: self.shell.show_home,
            show_bookmark: active.is_some() && !url.is_empty(),
            bookmarked: self.shell.bookmarked,
            show_downloads: self.shell.show_downloads,
            downloads_active: self.shell.downloads_active,
            show_profile: self.shell.show_profile,
            show_menu: true,
            url,
            error: false,
            spinner: self.spinner,
            security: active.as_ref().map_or(Security::Unknown, |tab| match tab.security {
                NowBrowserSecurity::SECURE => Security::Secure,
                NowBrowserSecurity::WARNING => Security::Warning,
                NowBrowserSecurity::DANGEROUS => Security::Dangerous,
                NowBrowserSecurity::INTERNAL => Security::Internal,
                _ => Security::NotSecure,
            }),
            zoom_percent: active.as_ref().map_or(0, |tab| tab.zoom_percent),
            progress: active
                .as_ref()
                .filter(|tab| tab.state.contains(NowBrowserTabFlags::LOADING))
                .map(|tab| tab.load_progress),
        }
    }

    /// Shows the tabs and the address field as they are now.
    fn sync(&mut self) {
        let page = self.page();
        if !self.toolbar.address().focused() {
            self.toolbar.address_mut().show(&page.url);
        }
        self.toolbar.show(&page);
    }

    /// Applies a tab's state from the server.
    pub fn tab(&mut self, state: NowBrowserTabStateMsg) {
        let before = self.active().map(|tab| tab.context.tab_id);
        let id = state.context.tab_id;
        match self.tabs.get_mut(&id) {
            Some(tab) => merge(tab, &state),
            None => {
                self.tabs.insert(id, state);
            }
        }
        let active = self.active().map(|tab| tab.context.tab_id);
        if let (Some(known), Some(active)) = (&self.awaiting, active)
            && !known.contains(&active)
        {
            self.awaiting = None;
            self.sync();
            self.toolbar.address_mut().await_address("");
            self.toolbar.refresh();
            return;
        }
        self.sync_after(before);
    }

    /// A tab went away.
    pub fn closed(&mut self, id: u32) {
        let before = self.active().map(|tab| tab.context.tab_id);
        if let Some(removed) = self.tabs.remove(&id)
            && !removed.url.is_empty()
            && removed.url != BLANK_PAGE
        {
            self.closed_tabs.push(removed.url);
            if self.closed_tabs.len() > MAX_CLOSED_TABS {
                let overflow = self.closed_tabs.len() - MAX_CLOSED_TABS;
                self.closed_tabs.drain(..overflow);
            }
        }
        self.sync_after(before);
    }

    /// Shows the tabs once the active one may have changed from `before`, which takes the focus away from an address
    /// being typed for the previous one.
    fn sync_after(&mut self, before: Option<u32>) {
        self.sync();
        if self.active().map(|tab| tab.context.tab_id) != before && self.toolbar.address().focused() {
            self.blur();
        }
    }

    /// Forgets every tab, as the server is about to send them anew.
    pub fn forget_tabs(&mut self) {
        self.tabs.clear();
        self.sync();
    }

    /// What is at (`x`, `y`) device pixels of the chrome.
    pub fn hit(&self, x: f64, y: f64) -> Hit {
        self.toolbar.hit(x, y)
    }

    /// The active tab and the back or forward button at (`x`, `y`) device pixels, when the tab has history that way.
    pub fn history_button(&self, x: f64, y: f64) -> Option<(u32, HistoryButton)> {
        let tab = self.active().filter(|_| self.shown())?;
        let button = self.toolbar.history_button(x, y)?;
        let way = match button {
            HistoryButton::Back => NowBrowserTabFlags::CAN_GO_BACK,
            HistoryButton::Forward => NowBrowserTabFlags::CAN_GO_FORWARD,
        };
        tab.state.contains(way).then_some((tab.context.tab_id, button))
    }

    /// The menu of the tab at (`x`, `y`) device pixels, which a secondary press shows.
    pub fn tab_menu(&self, x: f64, y: f64) -> Option<TabMenu> {
        let index = self.toolbar.tab_at(x, y).filter(|_| self.shown())?;
        let ordered = self.ordered();
        let tab = *ordered.get(index)?;
        let id = tab.context.tab_id;
        // Like Chrome and Edge, Close Others and Close to the Right leave pinned tabs intact.
        let others: Vec<u32> = ordered
            .iter()
            .filter(|t| t.context.tab_id != id && !t.state.contains(NowBrowserTabFlags::PINNED))
            .map(|t| t.context.tab_id)
            .collect();
        let to_right: Vec<u32> = ordered
            .iter()
            .skip(index + 1)
            .filter(|t| !t.state.contains(NowBrowserTabFlags::PINNED))
            .map(|t| t.context.tab_id)
            .collect();
        Some(TabMenu {
            tab: id,
            muted: tab.state.contains(NowBrowserTabFlags::MUTED),
            pinned: tab.state.contains(NowBrowserTabFlags::PINNED),
            others,
            to_right,
            can_reopen: !self.closed_tabs.is_empty(),
        })
    }

    /// The active tab's connection, once the user clicked the lock or information icon, for the window to show.
    pub fn take_site_info(&mut self) -> Option<String> {
        if !std::mem::take(&mut self.site_info) {
            return None;
        }
        let tab = self.active()?;
        let summary = match (tab.security, tab.security_summary.as_str()) {
            (NowBrowserSecurity::INTERNAL, _) => "This is a page of the browser".to_owned(),
            (NowBrowserSecurity::SECURE, "") => "Connection is secure".to_owned(),
            (_, "") => "Your connection to this site is not secure".to_owned(),
            (_, summary) => summary.to_owned(),
        };
        Some(summary)
    }

    /// Whether the address field has the keyboard.
    pub fn takes_keys(&self) -> bool {
        self.shown() && self.toolbar.address().focused()
    }

    /// Whether a press on the chrome is still down, so the chrome takes the pointer wherever it goes.
    pub fn has_capture(&self) -> bool {
        self.toolbar.has_capture()
    }

    pub fn pointer_move(&mut self, x: f64, y: f64) {
        self.toolbar.pointer_move(x, y);
    }

    pub fn pointer_leave(&mut self) {
        self.toolbar.pointer_leave();
    }

    /// Presses or releases the primary button at (`x`, `y`) device pixels of the chrome, and returns the commands
    /// and shell actions that triggers.
    pub fn pointer_button(&mut self, x: f64, y: f64, pressed: bool) -> PointerResult {
        let mut result = PointerResult::default();
        let commands = self.toolbar.pointer_button(x, y, pressed);
        for command in commands {
            let (msg, action) = self.command(command);
            if let Some(msg) = msg {
                result.commands.push(msg);
            }
            if let Some(action) = action {
                result.actions.push(action);
            }
        }
        result
    }

    /// Gives the keyboard back to the page, showing the active tab's address again.
    pub fn blur(&mut self) {
        let url = self.url();
        self.toolbar.address_mut().blur(&url);
        self.toolbar.refresh();
    }

    /// Gives the keyboard to the address field with everything selected.
    pub fn focus_address(&mut self) {
        self.toolbar.address_mut().focus();
        self.toolbar.refresh();
    }

    /// Types `text` into the address field.
    pub fn text(&mut self, text: &str) {
        if self.takes_keys() {
            self.toolbar.address_mut().type_text(text);
            self.toolbar.refresh();
        }
    }

    /// Puts `text` from the clipboard in the address field.
    pub fn paste(&mut self, text: &str) {
        if self.takes_keys() {
            self.toolbar.address_mut().type_text(text);
            self.toolbar.refresh();
        }
    }

    /// Follows a key going down: the address field's editing while it has focus, else the browser's shortcuts.
    pub fn key(&mut self, key: Key, modifiers: Modifiers) -> KeyOutcome {
        if !self.shown() {
            return KeyOutcome::Page;
        }
        // Global Clear Browsing Data shortcut wins even while the address field is focused.
        if key == Key::Delete && modifiers.ctrl && modifiers.shift && !modifiers.alt {
            return KeyOutcome::Chrome {
                commands: Vec::new(),
                actions: vec![ChromeAction::OpenClearData],
            };
        }
        if self.toolbar.address().focused() {
            if !modifiers.ctrl && !modifiers.alt {
                match key {
                    Key::Up => {
                        return KeyOutcome::Chrome {
                            commands: Vec::new(),
                            actions: vec![ChromeAction::OmniboxMove(-1)],
                        };
                    }
                    Key::Down => {
                        return KeyOutcome::Chrome {
                            commands: Vec::new(),
                            actions: vec![ChromeAction::OmniboxMove(1)],
                        };
                    }
                    _ => {}
                }
            }
            return match self.toolbar.address_mut().key(key, modifiers) {
                AddressKey::Unhandled => {
                    // Browser shortcuts still apply; ordinary keys are left to the platform's text input.
                    match self.shortcut(key, modifiers) {
                        Some((commands, actions)) => KeyOutcome::Chrome { commands, actions },
                        None => KeyOutcome::TextInput,
                    }
                }
                AddressKey::Consumed => {
                    self.toolbar.refresh();
                    KeyOutcome::Chrome {
                        commands: Vec::new(),
                        actions: vec![ChromeAction::OmniboxChanged],
                    }
                }
                AddressKey::Submit(text) => {
                    self.toolbar.refresh();
                    let actions = if text.is_empty() {
                        vec![ChromeAction::OmniboxChanged]
                    } else {
                        vec![
                            ChromeAction::SubmitAddress { text, new_tab: false },
                            ChromeAction::OmniboxChanged,
                        ]
                    };
                    KeyOutcome::Chrome {
                        commands: Vec::new(),
                        actions,
                    }
                }
                AddressKey::SubmitNewTab(text) => {
                    self.toolbar.refresh();
                    let actions = if text.is_empty() {
                        vec![ChromeAction::OmniboxChanged]
                    } else {
                        vec![
                            ChromeAction::SubmitAddress { text, new_tab: true },
                            ChromeAction::OmniboxChanged,
                        ]
                    };
                    KeyOutcome::Chrome {
                        commands: Vec::new(),
                        actions,
                    }
                }
                AddressKey::Copy(text) => {
                    self.toolbar.refresh();
                    KeyOutcome::Copy(text)
                }
                AddressKey::Paste => KeyOutcome::Paste,
                AddressKey::Cancel => {
                    self.blur();
                    KeyOutcome::Chrome {
                        commands: Vec::new(),
                        actions: vec![ChromeAction::OmniboxChanged],
                    }
                }
            };
        }
        match self.shortcut(key, modifiers) {
            Some((commands, actions)) => KeyOutcome::Chrome { commands, actions },
            None => KeyOutcome::Page,
        }
    }

    /// The browser's own shortcuts, which the window keeps from the page while it draws the chrome.
    fn shortcut(
        &mut self,
        key: Key,
        modifiers: Modifiers,
    ) -> Option<(Vec<NowBrowserTabCommandMsg>, Vec<ChromeAction>)> {
        let active = self.active().map(|tab| tab.context.tab_id);
        let on_active = |command: Command| active.map(|id| NowBrowserTabCommandMsg::new(id, command));
        let mut commands = Vec::new();
        let mut actions = Vec::new();
        match key {
            Key::Character('l' | 'L') if modifiers.ctrl && !modifiers.alt && !modifiers.shift => {
                self.focus_address();
                actions.push(ChromeAction::OmniboxChanged);
            }
            Key::Character('d' | 'D') if modifiers.alt && !modifiers.ctrl => {
                self.focus_address();
                actions.push(ChromeAction::OmniboxChanged);
            }
            Key::Character('d' | 'D') if modifiers.ctrl && !modifiers.alt && !modifiers.shift => {
                actions.push(ChromeAction::ToggleBookmark);
            }
            Key::Character('t' | 'T') if modifiers.ctrl && modifiers.shift && !modifiers.alt => {
                commands.extend(self.reopen_closed_tab());
            }
            Key::Character('t' | 'T') if modifiers.ctrl && !modifiers.alt => {
                let (msg, act) = self.command(ToolbarCommand::NewTab);
                commands.extend(msg);
                actions.extend(act);
            }
            Key::Character('w' | 'W') | Key::F4 if modifiers.ctrl && !modifiers.alt && !modifiers.shift => {
                if let Some(id) = active {
                    let outcome = self.close_tab(id);
                    commands.extend(outcome.commands);
                    actions.extend(outcome.actions);
                }
            }
            Key::Character('n' | 'N') if modifiers.ctrl && modifiers.shift && !modifiers.alt => {
                actions.push(ChromeAction::NewGuestWindow);
            }
            Key::Character('n' | 'N') if modifiers.ctrl && !modifiers.alt => {
                actions.push(ChromeAction::NewWindow);
            }
            Key::Character('r' | 'R') if modifiers.ctrl && modifiers.shift && !modifiers.alt => {
                commands.extend(on_active(Command::RELOAD).map(|msg| msg.with_value(1)));
            }
            Key::Character('r' | 'R') if modifiers.ctrl && !modifiers.alt => {
                commands.extend(on_active(Command::RELOAD));
            }
            Key::F5 if modifiers.ctrl || modifiers.shift => {
                commands.extend(on_active(Command::RELOAD).map(|msg| msg.with_value(1)));
            }
            Key::F5 => {
                commands.extend(on_active(Command::RELOAD));
            }
            Key::F11 if !modifiers.ctrl && !modifiers.alt => {
                actions.push(ChromeAction::ToggleFullscreen);
            }
            Key::Character('p' | 'P') if modifiers.ctrl && !modifiers.alt && !modifiers.shift => {
                commands.extend(on_active(Command::PRINT));
            }
            Key::Character('h' | 'H') if modifiers.ctrl && !modifiers.alt && !modifiers.shift => {
                actions.push(ChromeAction::OpenHistory);
            }
            Key::Character('j' | 'J') if modifiers.ctrl && !modifiers.alt && !modifiers.shift => {
                actions.push(ChromeAction::ToggleDownloads);
            }
            Key::Character('b' | 'B') if modifiers.ctrl && modifiers.shift && !modifiers.alt => {
                actions.push(ChromeAction::ToggleBookmarksBar);
            }
            Key::Character('o' | 'O') if modifiers.ctrl && modifiers.shift && !modifiers.alt => {
                actions.push(ChromeAction::OpenBookmarksManager);
            }
            Key::Character(',') if modifiers.ctrl && !modifiers.alt && !modifiers.shift => {
                actions.push(ChromeAction::OpenSettings);
            }
            Key::Delete if modifiers.ctrl && modifiers.shift && !modifiers.alt => {
                actions.push(ChromeAction::OpenClearData);
            }
            Key::Character('+' | '=') if modifiers.ctrl && !modifiers.alt => {
                commands.extend(self.zoom_step_command(1));
            }
            Key::Character('-') if modifiers.ctrl && !modifiers.alt => {
                commands.extend(self.zoom_step_command(-1));
            }
            Key::Character('0') if modifiers.ctrl && !modifiers.alt && !modifiers.shift => {
                commands.extend(self.zoom_step_command(0));
            }
            Key::Character(digit @ '1'..='9') if modifiers.ctrl && !modifiers.alt && !modifiers.shift => {
                let tabs = self.ordered();
                let target = if digit == '9' {
                    tabs.last()
                } else {
                    tabs.get((digit as usize) - ('1' as usize))
                };
                if let Some(tab) = target {
                    commands.push(NowBrowserTabCommandMsg::new(tab.context.tab_id, Command::ACTIVATE));
                }
            }
            Key::Left if modifiers.alt && !modifiers.ctrl => {
                commands.extend(on_active(Command::BACK));
            }
            Key::Right if modifiers.alt && !modifiers.ctrl => {
                commands.extend(on_active(Command::FORWARD));
            }
            Key::Home if modifiers.alt && !modifiers.ctrl => {
                actions.push(ChromeAction::GoHome);
            }
            Key::Tab | Key::PageDown | Key::PageUp if modifiers.ctrl => {
                let backwards = key == Key::PageUp || (key == Key::Tab && modifiers.shift);
                let tabs = self.ordered();
                let Some(index) = tabs.iter().position(|tab| Some(tab.context.tab_id) == active) else {
                    return Some((Vec::new(), Vec::new()));
                };
                let next = if backwards {
                    (index + tabs.len() - 1) % tabs.len()
                } else {
                    (index + 1) % tabs.len()
                };
                commands.push(NowBrowserTabCommandMsg::new(
                    tabs[next].context.tab_id,
                    Command::ACTIVATE,
                ));
            }
            _ => return None,
        }
        Some((commands, actions))
    }

    /// The command and/or shell action a toolbar click triggers.
    fn command(&mut self, command: ToolbarCommand) -> (Option<NowBrowserTabCommandMsg>, Option<ChromeAction>) {
        let active = self.active().map(|tab| tab.context.tab_id);
        let ordered: Vec<u32> = self.ordered().iter().map(|tab| tab.context.tab_id).collect();
        match command {
            ToolbarCommand::Activate(index) => (
                ordered
                    .get(index)
                    .map(|&id| NowBrowserTabCommandMsg::new(id, Command::ACTIVATE)),
                None,
            ),
            ToolbarCommand::Close(index) => {
                if let Some(&id) = ordered.get(index) {
                    if self.tabs.len() <= 1 {
                        (None, Some(ChromeAction::CloseWindow))
                    } else {
                        (Some(NowBrowserTabCommandMsg::new(id, Command::CLOSE)), None)
                    }
                } else {
                    (None, None)
                }
            }
            ToolbarCommand::MoveTab { from, to } => (
                ordered.get(from).and_then(|&id| {
                    u32::try_from(to)
                        .ok()
                        .map(|index| NowBrowserTabCommandMsg::new(id, Command::MOVE).with_value(index))
                }),
                None,
            ),
            ToolbarCommand::NewTab => {
                let url = self.shell.new_tab_url.clone();
                (self.new_tab_command(url), None)
            }
            ToolbarCommand::Back => (active.map(|id| NowBrowserTabCommandMsg::new(id, Command::BACK)), None),
            ToolbarCommand::Forward => (
                active.map(|id| NowBrowserTabCommandMsg::new(id, Command::FORWARD)),
                None,
            ),
            ToolbarCommand::Reload => (active.map(|id| NowBrowserTabCommandMsg::new(id, Command::RELOAD)), None),
            ToolbarCommand::Stop => (active.map(|id| NowBrowserTabCommandMsg::new(id, Command::STOP)), None),
            ToolbarCommand::ToggleMute(index) => (
                ordered.get(index).and_then(|id| self.tabs.get(id)).map(|tab| {
                    let muted = tab.state.contains(NowBrowserTabFlags::MUTED);
                    NowBrowserTabCommandMsg::new(tab.context.tab_id, Command::SET_MUTED).with_value(u32::from(!muted))
                }),
                None,
            ),
            ToolbarCommand::ResetZoom => (
                active.map(|id| NowBrowserTabCommandMsg::new(id, Command::SET_ZOOM).with_value(0)),
                None,
            ),
            ToolbarCommand::SiteInfo => {
                self.site_info = active.is_some();
                (None, None)
            }
            ToolbarCommand::Home => (None, Some(ChromeAction::GoHome)),
            ToolbarCommand::ToggleBookmark => (None, Some(ChromeAction::ToggleBookmark)),
            ToolbarCommand::Downloads => (None, Some(ChromeAction::ToggleDownloads)),
            ToolbarCommand::Profiles => (None, Some(ChromeAction::OpenProfiles)),
            ToolbarCommand::Menu => (None, Some(ChromeAction::OpenMenu)),
        }
    }
}

/// Steps `current` zoom percent along [`ZOOM_LEVELS`].
fn next_zoom(current: u32, direction: i32) -> u32 {
    if direction > 0 {
        ZOOM_LEVELS
            .iter()
            .copied()
            .find(|&level| level > current)
            .unwrap_or(*ZOOM_LEVELS.last().expect("non-empty zoom ladder"))
    } else {
        ZOOM_LEVELS
            .iter()
            .rev()
            .copied()
            .find(|&level| level < current)
            .unwrap_or(*ZOOM_LEVELS.first().expect("non-empty zoom ladder"))
    }
}

/// Takes the fields `update` names as changed into `tab`.
fn merge(tab: &mut NowBrowserTabStateMsg, update: &NowBrowserTabStateMsg) {
    let changed = update.changed;
    if changed.contains(NowBrowserTabChanged::STATE) {
        tab.state = update.state;
    }
    if changed.contains(NowBrowserTabChanged::INDEX) {
        tab.index = update.index;
    }
    if changed.contains(NowBrowserTabChanged::LOAD_PROGRESS) {
        tab.load_progress = update.load_progress;
    }
    if changed.contains(NowBrowserTabChanged::ZOOM) {
        tab.zoom_percent = update.zoom_percent;
    }
    if changed.contains(NowBrowserTabChanged::SECURITY) {
        tab.security = update.security;
        tab.security_summary.clone_from(&update.security_summary);
    }
    if changed.contains(NowBrowserTabChanged::FAVICON) {
        tab.favicon = update.favicon;
    }
    if changed.contains(NowBrowserTabChanged::TITLE) {
        tab.title.clone_from(&update.title);
    }
    if changed.contains(NowBrowserTabChanged::URL) {
        tab.url.clone_from(&update.url);
        tab.origin.clone_from(&update.origin);
    }
    if changed.contains(NowBrowserTabChanged::DOCUMENT) {
        tab.context.document_id = update.context.document_id;
    }
    tab.opener_tab_id = update.opener_tab_id;
}

/// The chrome's name for a key the window reports, if the chrome uses it.
pub fn chrome_key(key: rustolonia::Key) -> Option<Key> {
    use rustolonia::Key as K;

    Some(match key {
        K::Return => Key::Enter,
        K::Escape => Key::Escape,
        K::Back => Key::Backspace,
        K::Delete => Key::Delete,
        K::Left => Key::Left,
        K::Right => Key::Right,
        K::Up => Key::Up,
        K::Down => Key::Down,
        K::PageUp => Key::PageUp,
        K::PageDown => Key::PageDown,
        K::Home => Key::Home,
        K::End => Key::End,
        K::Tab => Key::Tab,
        K::F4 => Key::F4,
        K::F5 => Key::F5,
        K::F11 => Key::F11,
        K::D0 | K::NumPad0 => Key::Character('0'),
        K::D1 | K::NumPad1 => Key::Character('1'),
        K::D2 | K::NumPad2 => Key::Character('2'),
        K::D3 | K::NumPad3 => Key::Character('3'),
        K::D4 | K::NumPad4 => Key::Character('4'),
        K::D5 | K::NumPad5 => Key::Character('5'),
        K::D6 | K::NumPad6 => Key::Character('6'),
        K::D7 | K::NumPad7 => Key::Character('7'),
        K::D8 | K::NumPad8 => Key::Character('8'),
        K::D9 | K::NumPad9 => Key::Character('9'),
        K::OemPlus | K::Add => Key::Character('+'),
        K::OemMinus | K::Subtract => Key::Character('-'),
        K::OemComma => Key::Character(','),
        K::A => Key::Character('a'),
        K::B => Key::Character('b'),
        K::C => Key::Character('c'),
        K::D => Key::Character('d'),
        K::H => Key::Character('h'),
        K::J => Key::Character('j'),
        K::L => Key::Character('l'),
        K::N => Key::Character('n'),
        K::O => Key::Character('o'),
        K::P => Key::Character('p'),
        K::R => Key::Character('r'),
        K::T => Key::Character('t'),
        K::V => Key::Character('v'),
        K::W => Key::Character('w'),
        K::X => Key::Character('x'),
        _ => return None,
    })
}

/// Resolves a chrome key from the logical key, falling back to physical key and reported key symbol
/// when synthetic or non-US keyboard input leaves `key` as `Key::None`.
pub fn chrome_key_from_input(
    key: Option<rustolonia::Key>,
    physical_key: Option<rustolonia::PhysicalKey>,
    key_symbol: Option<&str>,
) -> Option<Key> {
    if let Some(mapped) = key.and_then(chrome_key) {
        return Some(mapped);
    }
    if let Some(mapped) = physical_key.and_then(chrome_physical_key) {
        return Some(mapped);
    }
    key_symbol.and_then(chrome_symbol_key)
}

fn chrome_physical_key(physical: rustolonia::PhysicalKey) -> Option<Key> {
    use rustolonia::PhysicalKey as P;

    Some(match physical {
        P::Enter | P::NumPadEnter => Key::Enter,
        P::Escape => Key::Escape,
        P::Backspace => Key::Backspace,
        P::Delete => Key::Delete,
        P::ArrowLeft => Key::Left,
        P::ArrowRight => Key::Right,
        P::ArrowUp => Key::Up,
        P::ArrowDown => Key::Down,
        P::PageUp => Key::PageUp,
        P::PageDown => Key::PageDown,
        P::Home => Key::Home,
        P::End => Key::End,
        P::Tab => Key::Tab,
        P::F4 => Key::F4,
        P::F5 => Key::F5,
        P::F11 => Key::F11,
        P::Digit0 | P::NumPad0 => Key::Character('0'),
        P::Digit1 | P::NumPad1 => Key::Character('1'),
        P::Digit2 | P::NumPad2 => Key::Character('2'),
        P::Digit3 | P::NumPad3 => Key::Character('3'),
        P::Digit4 | P::NumPad4 => Key::Character('4'),
        P::Digit5 | P::NumPad5 => Key::Character('5'),
        P::Digit6 | P::NumPad6 => Key::Character('6'),
        P::Digit7 | P::NumPad7 => Key::Character('7'),
        P::Digit8 | P::NumPad8 => Key::Character('8'),
        P::Digit9 | P::NumPad9 => Key::Character('9'),
        P::Equal | P::NumPadAdd => Key::Character('+'),
        P::Minus | P::NumPadSubtract => Key::Character('-'),
        P::Comma => Key::Character(','),
        P::A => Key::Character('a'),
        P::B => Key::Character('b'),
        P::C => Key::Character('c'),
        P::D => Key::Character('d'),
        P::H => Key::Character('h'),
        P::J => Key::Character('j'),
        P::L => Key::Character('l'),
        P::N => Key::Character('n'),
        P::O => Key::Character('o'),
        P::P => Key::Character('p'),
        P::R => Key::Character('r'),
        P::T => Key::Character('t'),
        P::V => Key::Character('v'),
        P::W => Key::Character('w'),
        P::X => Key::Character('x'),
        _ => return None,
    })
}

fn chrome_symbol_key(symbol: &str) -> Option<Key> {
    match symbol {
        "+" | "=" => Some(Key::Character('+')),
        "-" => Some(Key::Character('-')),
        "," => Some(Key::Character(',')),
        _ => {
            let mut chars = symbol.chars();
            let ch = chars.next()?;
            if chars.next().is_none() && ch.is_ascii_alphanumeric() {
                Some(Key::Character(ch.to_ascii_lowercase()))
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use now_browser_pdu::NowBrowserContext;

    use super::*;

    fn state(id: u32, index: u32, url: &str, active: bool) -> NowBrowserTabStateMsg {
        let mut state = NowBrowserTabStateMsg::new(NowBrowserContext {
            tab_id: id,
            document_id: 0,
        });
        state.index = index;
        url.clone_into(&mut state.url);
        state.state.set(NowBrowserTabFlags::ACTIVE, active);
        state
    }

    fn chrome() -> Chrome {
        let mut chrome = Chrome::new(1280, 1.0).unwrap();
        chrome.set_mode(Mode::Client);
        chrome.tab(state(1, 0, "https://a.test/", true));
        chrome.tab(state(2, 1, "https://b.test/", false));
        chrome
    }

    const CTRL: Modifiers = Modifiers {
        ctrl: true,
        shift: false,
        alt: false,
        meta: false,
    };

    // oracle: NOW_BROWSER_TAB_STATE_MSG: changedFields names the fields that carry new values; the others keep the
    // last values the client received
    // mutant: an update replacing the whole tab, or ignoring what it names
    #[test]
    fn tab_states_merge_only_what_changed() {
        let mut chrome = chrome();
        let mut update = state(1, 0, "https://ignored.test/", true);
        update.changed = NowBrowserTabChanged::TITLE;
        "Alpha".clone_into(&mut update.title);
        chrome.tab(update);
        let tab = &chrome.tabs[&1];
        assert_eq!((tab.title.as_str(), tab.url.as_str()), ("Alpha", "https://a.test/"));
        assert_eq!(chrome.title(), Some("Alpha"));
        assert_eq!(chrome.toolbar.address().text(), "https://a.test/");

        let mut update = state(2, 1, "", true);
        update.changed = NowBrowserTabChanged::STATE;
        chrome.tab(update);
        let mut update = state(1, 0, "", false);
        update.changed = NowBrowserTabChanged::STATE;
        chrome.tab(update);
        assert_eq!(
            chrome.toolbar.address().text(),
            "https://b.test/",
            "the address follows the active tab"
        );
        chrome.closed(2);
        assert_eq!(chrome.page().tabs.len(), 1);
    }

    // oracle: Chrome's address field shows the newly active tab's address when the tab it was typed for goes away
    // mutant: the focus and the empty text of a closed new tab kept over the tab that becomes active
    #[test]
    fn closing_the_tab_being_typed_for_shows_the_next_address() {
        let mut chrome = chrome();
        let mut update = state(2, 1, "", true);
        update.changed = NowBrowserTabChanged::STATE;
        chrome.tab(update);
        let mut update = state(1, 0, "", false);
        update.changed = NowBrowserTabChanged::STATE;
        chrome.tab(update);
        chrome.focus_address();
        chrome.text("half typed");
        // The server activates the other tab before it reports the closed one.
        let mut update = state(1, 0, "", true);
        update.changed = NowBrowserTabChanged::STATE;
        chrome.tab(update);
        chrome.closed(2);
        assert!(!chrome.takes_keys());
        assert_eq!(chrome.toolbar.address().text(), "https://a.test/");
        // A background tab's update leaves an address being typed alone.
        chrome.focus_address();
        chrome.text("typing");
        let mut update = state(1, 0, "", true);
        update.changed = NowBrowserTabChanged::TITLE;
        "Alpha".clone_into(&mut update.title);
        chrome.tab(update);
        assert!(chrome.takes_keys());
    }

    // oracle: NOW_BROWSER_TAB_STATE_MSG: AUDIBLE 0x10 and MUTED 0x20 state flags, zoomPercent, loadProgress in
    // thousandths while LOADING, and security; Set muted 1 mutes and 0 unmutes, Set zoom 0 resets
    // mutant: a muted tab drawn as playing, progress kept after the load, or the mute entry sending the same state
    #[test]
    fn tab_sound_zoom_progress_and_security_reach_the_toolbar() {
        let mut chrome = chrome();
        let mut update = state(1, 0, "", true);
        update.changed = NowBrowserTabChanged::STATE
            | NowBrowserTabChanged::ZOOM
            | NowBrowserTabChanged::LOAD_PROGRESS
            | NowBrowserTabChanged::SECURITY;
        update.state |= NowBrowserTabFlags::AUDIBLE | NowBrowserTabFlags::LOADING;
        update.zoom_percent = 125;
        update.load_progress = 300;
        update.security = NowBrowserSecurity::DANGEROUS;
        chrome.tab(update.clone());
        let page = chrome.page();
        assert_eq!(page.tabs[0].audio, TabAudio::Playing);
        assert_eq!(
            (page.zoom_percent, page.progress, page.security),
            (125, Some(300), Security::Dangerous)
        );

        update.state = NowBrowserTabFlags::ACTIVE | NowBrowserTabFlags::AUDIBLE | NowBrowserTabFlags::MUTED;
        chrome.tab(update);
        let page = chrome.page();
        assert_eq!(page.tabs[0].audio, TabAudio::Muted);
        assert_eq!(page.progress, None);

        let menu = TabMenu {
            tab: 1,
            muted: true,
            pinned: false,
            others: vec![2],
            to_right: vec![2],
            can_reopen: false,
        };
        assert_eq!(TabMenuEntry::ToggleMute.label(true, false), "Unmute tab");
        assert_eq!(TabMenuEntry::TogglePin.label(false, false), "Pin tab");
        assert_eq!(TabMenuEntry::TogglePin.label(false, true), "Unpin tab");
        assert_eq!(
            chrome.execute_tab_menu(&menu, TabMenuEntry::TogglePin).commands,
            [NowBrowserTabCommandMsg::new(1, Command::SET_PINNED).with_value(1)]
        );
        assert_eq!(
            chrome.execute_tab_menu(&menu, TabMenuEntry::ToggleMute).commands,
            [NowBrowserTabCommandMsg::new(1, Command::SET_MUTED).with_value(0)]
        );
        assert_eq!(
            chrome.execute_tab_menu(&menu, TabMenuEntry::CloseOthers).commands,
            [NowBrowserTabCommandMsg::new(2, Command::CLOSE)]
        );
        assert_eq!(
            chrome.command(ToolbarCommand::ToggleMute(0)),
            (
                Some(NowBrowserTabCommandMsg::new(1, Command::SET_MUTED).with_value(0)),
                None
            )
        );
        assert_eq!(
            chrome.command(ToolbarCommand::ResetZoom),
            (
                Some(NowBrowserTabCommandMsg::new(1, Command::SET_ZOOM).with_value(0)),
                None
            )
        );
        assert_eq!(chrome.command(ToolbarCommand::SiteInfo), (None, None));
        assert_eq!(
            chrome.take_site_info().as_deref(),
            Some("Your connection to this site is not secure")
        );
        assert_eq!(chrome.take_site_info(), None, "once per click");
    }

    #[test]
    fn chrome_key_from_input_falls_back_to_physical_key_and_key_symbol() {
        assert_eq!(
            chrome_key_from_input(Some(rustolonia::Key::None), None, Some("=")),
            Some(Key::Character('+'))
        );
        assert_eq!(
            chrome_key_from_input(Some(rustolonia::Key::None), None, Some("+")),
            Some(Key::Character('+'))
        );
        assert_eq!(
            chrome_key_from_input(Some(rustolonia::Key::None), None, Some("-")),
            Some(Key::Character('-'))
        );
        assert_eq!(
            chrome_key_from_input(Some(rustolonia::Key::None), None, Some(",")),
            Some(Key::Character(','))
        );
        assert_eq!(
            chrome_key_from_input(None, Some(rustolonia::PhysicalKey::Equal), None),
            Some(Key::Character('+'))
        );
        assert_eq!(
            chrome_key_from_input(None, Some(rustolonia::PhysicalKey::Comma), None),
            Some(Key::Character(','))
        );
        assert_eq!(
            chrome_key_from_input(None, Some(rustolonia::PhysicalKey::F11), None),
            Some(Key::F11)
        );
    }

    // oracle: NOW_BROWSER_TAB_COMMAND_MSG: Navigate carries the typed text for the active tab; Back, Reload, Close and
    // Activate name their tab
    // mutant: a typed address sent for another tab, or a shortcut reaching the page instead of the server
    #[test]
    fn typed_addresses_and_shortcuts_become_tab_commands() {
        let mut chrome = chrome();
        assert_eq!(
            chrome.key(Key::Character('l'), CTRL),
            KeyOutcome::Chrome {
                commands: Vec::new(),
                actions: vec![ChromeAction::OmniboxChanged],
            }
        );
        assert!(chrome.takes_keys());
        assert_eq!(
            chrome.key(Key::Character('a'), Modifiers::default()),
            KeyOutcome::TextInput
        );
        assert_eq!(chrome.key(Key::Character('v'), CTRL), KeyOutcome::Paste);
        chrome.text("example.test");
        let KeyOutcome::Chrome { commands, actions } = chrome.key(Key::Enter, Modifiers::default()) else {
            panic!("the field takes Enter");
        };
        assert!(commands.is_empty());
        assert_eq!(
            actions,
            [
                ChromeAction::SubmitAddress {
                    text: "example.test".to_owned(),
                    new_tab: false,
                },
                ChromeAction::OmniboxChanged,
            ]
        );
        assert!(!chrome.takes_keys(), "Enter gives the keyboard back to the page");

        assert_eq!(chrome.key(Key::Character('a'), Modifiers::default()), KeyOutcome::Page);
        assert_eq!(
            chrome.key(Key::F5, Modifiers::default()),
            KeyOutcome::Chrome {
                commands: vec![NowBrowserTabCommandMsg::new(1, Command::RELOAD)],
                actions: Vec::new(),
            }
        );
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        assert_eq!(
            chrome.key(Key::Left, alt),
            KeyOutcome::Chrome {
                commands: vec![NowBrowserTabCommandMsg::new(1, Command::BACK)],
                actions: Vec::new(),
            }
        );
        assert_eq!(
            chrome.key(Key::Tab, CTRL),
            KeyOutcome::Chrome {
                commands: vec![NowBrowserTabCommandMsg::new(2, Command::ACTIVATE)],
                actions: Vec::new(),
            }
        );
        assert_eq!(
            chrome.key(Key::Character('w'), CTRL),
            KeyOutcome::Chrome {
                commands: vec![NowBrowserTabCommandMsg::new(1, Command::CLOSE)],
                actions: Vec::new(),
            }
        );

        // While the server draws the chrome, every key is the page's.
        chrome.set_mode(Mode::Server);
        assert_eq!(chrome.key(Key::F5, Modifiers::default()), KeyOutcome::Page);
    }

    #[test]
    fn zoom_ladder_reopen_closed_and_browser_shortcuts() {
        let mut chrome = chrome();
        let ctrl_shift = Modifiers {
            ctrl: true,
            shift: true,
            ..Modifiers::default()
        };
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };

        // Zoom in from default 100 -> 110, out -> 90, reset -> 0.
        assert_eq!(
            chrome.key(Key::Character('+'), CTRL),
            KeyOutcome::Chrome {
                commands: vec![NowBrowserTabCommandMsg::new(1, Command::SET_ZOOM).with_value(110)],
                actions: Vec::new(),
            }
        );
        assert_eq!(
            chrome.key(Key::Character('-'), CTRL),
            KeyOutcome::Chrome {
                commands: vec![NowBrowserTabCommandMsg::new(1, Command::SET_ZOOM).with_value(90)],
                actions: Vec::new(),
            }
        );
        assert_eq!(
            chrome.key(Key::Character('0'), CTRL),
            KeyOutcome::Chrome {
                commands: vec![NowBrowserTabCommandMsg::new(1, Command::SET_ZOOM).with_value(0)],
                actions: Vec::new(),
            }
        );

        // Hard reload, Print, Ctrl+1..9, Alt+Home, F11, shell overlays.
        assert_eq!(
            chrome.key(Key::Character('r'), ctrl_shift),
            KeyOutcome::Chrome {
                commands: vec![NowBrowserTabCommandMsg::new(1, Command::RELOAD).with_value(1)],
                actions: Vec::new(),
            }
        );
        assert_eq!(
            chrome.key(Key::Character('p'), CTRL),
            KeyOutcome::Chrome {
                commands: vec![NowBrowserTabCommandMsg::new(1, Command::PRINT)],
                actions: Vec::new(),
            }
        );
        assert_eq!(
            chrome.key(Key::Character('2'), CTRL),
            KeyOutcome::Chrome {
                commands: vec![NowBrowserTabCommandMsg::new(2, Command::ACTIVATE)],
                actions: Vec::new(),
            }
        );
        assert_eq!(
            chrome.key(Key::Character('9'), CTRL),
            KeyOutcome::Chrome {
                commands: vec![NowBrowserTabCommandMsg::new(2, Command::ACTIVATE)],
                actions: Vec::new(),
            }
        );
        assert_eq!(
            chrome.key(Key::Home, alt),
            KeyOutcome::Chrome {
                commands: Vec::new(),
                actions: vec![ChromeAction::GoHome],
            }
        );
        assert_eq!(
            chrome.key(Key::F11, Modifiers::default()),
            KeyOutcome::Chrome {
                commands: Vec::new(),
                actions: vec![ChromeAction::ToggleFullscreen],
            }
        );
        assert_eq!(
            chrome.key(Key::Delete, ctrl_shift),
            KeyOutcome::Chrome {
                commands: Vec::new(),
                actions: vec![ChromeAction::OpenClearData],
            }
        );

        // Closing a tab records its URL for Ctrl+Shift+T.
        chrome.closed(2);
        assert_eq!(
            chrome.key(Key::Character('t'), ctrl_shift),
            KeyOutcome::Chrome {
                commands: vec![
                    NowBrowserTabCommandMsg::new(1, Command::NEW_TAB).with_text("https://b.test/".to_owned())
                ],
                actions: Vec::new(),
            }
        );
    }

    // oracle: Chrome's new tab takes typing in an empty address field
    // mutant: the new tab's address field left without focus, or focused for a tab a page opened
    #[test]
    fn a_tab_the_user_opens_takes_typing_in_its_address_field() {
        let mut chrome = chrome();
        let KeyOutcome::Chrome { commands, .. } = chrome.key(Key::Character('t'), CTRL) else {
            panic!("Ctrl+T is the chrome's");
        };
        assert_eq!(commands[0].command, Command::NEW_TAB);
        assert!(!chrome.takes_keys(), "not before the tab exists");
        let mut update = state(1, 0, "", false);
        update.changed = NowBrowserTabChanged::STATE;
        chrome.tab(update);
        chrome.tab(state(3, 2, BLANK_PAGE, true));
        assert!(chrome.takes_keys());
        assert_eq!(chrome.toolbar.address().text(), "");

        // A tab a page opens leaves the focus alone.
        chrome.blur();
        let mut update = state(3, 2, "", false);
        update.changed = NowBrowserTabChanged::STATE;
        chrome.tab(update);
        chrome.tab(state(4, 3, "https://popup.test/", true));
        assert!(!chrome.takes_keys());
    }

    // oracle: the tab strip's buttons: a tab activates on press, the new tab button on release
    // mutant: a click on a tab activating another tab
    #[test]
    fn toolbar_clicks_name_the_tab_they_hit() {
        let mut chrome = chrome();
        // The second tab's slot starts after the first's; the strip lays both out at their widest.
        let result = chrome.pointer_button(300.0, 20.0, true);
        chrome.pointer_button(300.0, 20.0, false);
        assert_eq!(result.commands, [NowBrowserTabCommandMsg::new(2, Command::ACTIVATE)]);
        let rendered = chrome.render();
        assert!(!rendered.is_empty());
        for (rect, pixels) in rendered {
            assert_eq!(pixels.len(), rect.width as usize * rect.height as usize * 4);
        }
    }

    #[test]
    fn closing_last_tab_and_ctrl_f4_request_window_close_and_move_tab_emits_move() {
        let mut chrome = chrome();
        assert_eq!(
            chrome.command(ToolbarCommand::MoveTab { from: 0, to: 1 }),
            (Some(NowBrowserTabCommandMsg::new(1, Command::MOVE).with_value(1)), None)
        );
        // Close tab 2 so only tab 1 remains.
        chrome.closed(2);
        assert_eq!(chrome.tab_count(), 1);
        assert_eq!(
            chrome.key(Key::F4, CTRL),
            KeyOutcome::Chrome {
                commands: Vec::new(),
                actions: vec![ChromeAction::CloseWindow],
            }
        );
        assert_eq!(
            chrome.key(Key::Character('w'), CTRL),
            KeyOutcome::Chrome {
                commands: Vec::new(),
                actions: vec![ChromeAction::CloseWindow],
            }
        );
        assert_eq!(
            chrome.command(ToolbarCommand::Close(0)),
            (None, Some(ChromeAction::CloseWindow))
        );
    }
}
