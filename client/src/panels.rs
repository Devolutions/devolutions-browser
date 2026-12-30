//! What the window shows over the page besides the questions pages ask: the active tab's status text, the find bar,
//! the downloads and the menus of the back and forward buttons. The server hands each over NOW-BROWSER when the window
//! asks for it.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

use devolutions_browser_chrome::{HistoryButton, Theme};
use now_browser_pdu::now_proto_pdu::NowGuid;
use now_browser_pdu::{
    NowBrowserDownloadAction, NowBrowserDownloadState, NowBrowserDownloadStateMsg, NowBrowserExternalKind,
    NowBrowserIndicators, NowBrowserNotificationShowMsg, NowBrowserOpenExternalReqMsg, NowBrowserPopupItem,
    NowBrowserPopupItemFlags, NowBrowserPopupItemType, NowBrowserPopupShowMsg, NowBrowserTabHistoryRspMsg,
};
use rustolonia::{
    AppScope, AsControl, Border, Button, Color, CornerRadius, FontWeight, HorizontalAlignment, Key, KeyModifiers,
    MenuFlyout, MenuItem, NavigationMethod, Orientation, Paint, Panel, PlacementMode, ProgressBar, ScrollViewer,
    StackPanel, TextBlock, TextBox, TextWrapping, ThemeVariantScope, Thickness, VerticalAlignment,
};

use crate::storage::DownloadRecord;

/// The most downloads the scrollable panel lists (active + persisted), newest first.
const DOWNLOAD_ROWS: usize = 25;
/// The most entries a history menu lists, nearest first.
const HISTORY_ENTRIES: usize = 12;

fn theme_palette(theme: Theme) -> (Color, Color, Color, Color, Color, &'static str) {
    match theme {
        Theme::Light => (
            Color::rgb(0x20, 0x21, 0x24), // ink
            Color::rgb(0x5F, 0x63, 0x68), // muted
            Color::rgb(0xFF, 0xFF, 0xFF), // surface
            Color::rgb(0xF1, 0xF3, 0xF4), // status bg
            Color::rgb(0xD0, 0xD0, 0xD0), // border
            "Light",
        ),
        Theme::Dark => (
            Color::rgb(0xE8, 0xEA, 0xED), // ink
            Color::rgb(0x9A, 0xA0, 0xA6), // muted
            Color::rgb(0x29, 0x2A, 0x2D), // surface
            Color::rgb(0x29, 0x2A, 0x2D), // status bg
            Color::rgb(0x4A, 0x4C, 0x52), // border
            "Dark",
        ),
    }
}

/// Primary text on the default light panels.
const INK: Color = Color::rgb(0x20, 0x21, 0x24);
/// Secondary text on the default light panels.
const MUTED: Color = Color::rgb(0x5F, 0x63, 0x68);

/// A themed card floating over the page.
fn card(child: &impl AsControl, padding: Thickness) -> rustolonia::Result<(Border, ThemeVariantScope)> {
    let scope = ThemeVariantScope::new()?;
    scope.set_requested_theme_variant("Light")?;
    scope.set_child(child)?;
    let root = Border::new()?;
    root.set_child(&scope)?;
    root.set_padding(padding)?;
    root.set_corner_radius(CornerRadius::uniform(8.0))?;
    root.set_background(Some(Paint::from(Color::rgb(0xFF, 0xFF, 0xFF))))?;
    root.set_border_brush(Some(Paint::from(Color::rgb(0xD0, 0xD0, 0xD0))))?;
    root.set_border_thickness(Thickness::uniform(1.0))?;
    root.set_box_shadow("0 4 16 0 #40000000")?;
    root.set_visible(false)?;
    Ok((root, scope))
}

fn apply_card_theme(root: &Border, scope: &ThemeVariantScope, theme: Theme) -> rustolonia::Result<()> {
    let (_, _, surface, _, border, variant) = theme_palette(theme);
    scope.set_requested_theme_variant(variant)?;
    root.set_background(Some(Paint::from(surface)))?;
    root.set_border_brush(Some(Paint::from(border)))?;
    Ok(())
}

fn text(size: f64, color: Color) -> rustolonia::Result<TextBlock> {
    let block = TextBlock::new()?;
    block.set_font_size(size)?;
    block.set_foreground(Some(Paint::from(color)))?;
    block.set_text_trimming("CharacterEllipsis")?;
    Ok(block)
}

/// The active tab's status text, such as the target of the link under the pointer, in the page's bottom left corner.
pub struct StatusBubble {
    root: Border,
    text: TextBlock,
}

impl StatusBubble {
    pub fn new() -> rustolonia::Result<Self> {
        let text = text(12.0, INK)?;
        let root = Border::new()?;
        root.set_child(&text)?;
        root.set_padding(Thickness::new(8.0, 3.0, 8.0, 4.0))?;
        root.set_corner_radius(CornerRadius::new(0.0, 4.0, 0.0, 0.0))?;
        root.set_background(Some(Paint::from(Color::rgb(0xF1, 0xF3, 0xF4))))?;
        root.set_border_brush(Some(Paint::from(Color::rgb(0xD0, 0xD0, 0xD0))))?;
        root.set_border_thickness(Thickness::new(0.0, 1.0, 1.0, 0.0))?;
        root.set_max_width(640.0)?;
        root.set_horizontal_alignment(HorizontalAlignment::Left)?;
        root.set_vertical_alignment(VerticalAlignment::Bottom)?;
        // The pointer goes through it to the page.
        root.set_hit_test_visible(false)?;
        root.set_visible(false)?;
        Ok(Self { root, text })
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    /// Shows `text`, or hides the bubble when it is empty.
    pub fn show(&self, text: &str) -> rustolonia::Result<()> {
        if !text.is_empty() {
            self.text.set_text(text)?;
        }
        self.root.set_visible(!text.is_empty())
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let (ink, _, _, status_bg, border, _) = theme_palette(theme);
        self.text.set_foreground(Some(Paint::from(ink)))?;
        self.root.set_background(Some(Paint::from(status_bg)))?;
        self.root.set_border_brush(Some(Paint::from(border)))
    }
}

/// The note that a page went fullscreen, at the top of the screen for a few seconds, as Chrome shows it.
pub struct FullscreenHint {
    root: Border,
    text: TextBlock,
}

impl FullscreenHint {
    pub fn new() -> rustolonia::Result<Self> {
        let text = text(14.0, Color::rgb(0xFF, 0xFF, 0xFF))?;
        let root = Border::new()?;
        root.set_child(&text)?;
        root.set_padding(Thickness::new(16.0, 10.0, 16.0, 10.0))?;
        root.set_corner_radius(CornerRadius::uniform(8.0))?;
        root.set_background(Some(Paint::from(Color::argb(0xE6, 0x20, 0x21, 0x24))))?;
        root.set_margin(Thickness::new(16.0, 24.0, 16.0, 16.0))?;
        root.set_horizontal_alignment(HorizontalAlignment::Center)?;
        root.set_vertical_alignment(VerticalAlignment::Top)?;
        root.set_hit_test_visible(false)?;
        root.set_visible(false)?;
        Ok(Self { root, text })
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    /// Says that `site` is fullscreen, or hides the note for `None`.
    pub fn show(&self, site: Option<&str>) -> rustolonia::Result<()> {
        let owned = site.map(fullscreen_hint);
        self.show_message(owned.as_deref())
    }

    /// Shows a custom fullscreen notice, or hides the note for `None`.
    pub fn show_message(&self, message: Option<&str>) -> rustolonia::Result<()> {
        if let Some(message) = message {
            self.text.set_text(message)?;
        }
        self.root.set_visible(message.is_some())
    }
}

/// Hint displayed when the user toggles browser-level fullscreen (`F11`).
pub const BROWSER_FULLSCREEN_HINT: &str = "Press F11 or Esc to exit full screen";

/// What the fullscreen note says for `site`.
pub fn fullscreen_hint(site: &str) -> String {
    if site.is_empty() {
        "Press Esc to exit full screen".to_owned()
    } else {
        format!("{site} is now full screen. Press Esc to exit")
    }
}

/// What the user does with the find bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindEvent {
    /// The search text changed: a new search, or none when it is empty.
    Search(String),
    /// Go to the next match, or the previous one when not `forward`.
    Next {
        forward: bool,
    },
    Close,
}

/// The find bar, in the page's top right corner while it finds in a tab.
pub struct FindBar {
    root: Border,
    theme_scope: ThemeVariantScope,
    input: TextBox,
    count: TextBlock,
    /// The tab it finds in, while it shows.
    tab: Option<u32>,
}

impl FindBar {
    /// Builds the bar, hidden; what the user does with it goes to `events`.
    pub fn new(scope: &AppScope, events: Rc<dyn Fn(FindEvent)>) -> rustolonia::Result<Self> {
        let input = TextBox::new()?;
        input.set_width(220.0)?;
        input.set_placeholder_text("Find in page")?;
        {
            let events = Rc::clone(&events);
            let field = input.clone();
            input.on_text_changed(scope, move |()| {
                events(FindEvent::Search(field.text().ok().flatten().unwrap_or_default()));
            })?;
        }
        {
            let events = Rc::clone(&events);
            input.on_key_down(scope, move |key| {
                let forward = key.key_modifiers.bits() & KeyModifiers::SHIFT.bits() == 0;
                match key.key {
                    Key::Return | Key::F3 => events(FindEvent::Next { forward }),
                    Key::Escape => events(FindEvent::Close),
                    _ => return,
                }
                key.handled = true;
            })?;
        }
        let count = text(12.0, MUTED)?;
        count.set_min_width(64.0)?;
        count.set_vertical_alignment(VerticalAlignment::Center)?;
        let row = StackPanel::new()?;
        row.set_orientation(Orientation::Horizontal)?;
        row.set_spacing(6.0)?;
        row.children()?.add(input.clone())?;
        row.children()?.add(count.clone())?;
        for (label, tip, event) in [
            ("\u{2191}", "Previous match", FindEvent::Next { forward: false }),
            ("\u{2193}", "Next match", FindEvent::Next { forward: true }),
            ("\u{2715}", "Close", FindEvent::Close),
        ] {
            let button = Button::new()?;
            button.set_content_text(label)?;
            button.set_tool_tip_tip(tip)?;
            button.set_min_width(32.0)?;
            let events = Rc::clone(&events);
            button.on_click(scope, move |()| events(event.clone()))?;
            row.children()?.add(button)?;
        }
        let (root, theme_scope) = card(&row, Thickness::uniform(8.0))?;
        root.set_horizontal_alignment(HorizontalAlignment::Right)?;
        Ok(Self {
            root,
            theme_scope,
            input,
            count,
            tab: None,
        })
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let (_, muted, _, _, _, _) = theme_palette(theme);
        self.count.set_foreground(Some(Paint::from(muted)))?;
        apply_card_theme(&self.root, &self.theme_scope, theme)
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    /// The tab it finds in, while it shows.
    pub fn tab(&self) -> Option<u32> {
        self.tab
    }

    /// The search text.
    pub fn query(&self) -> rustolonia::Result<String> {
        Ok(self.input.text()?.unwrap_or_default())
    }

    /// Shows the bar for tab `tab`, with the keyboard and its text selected.
    pub fn open(&mut self, tab: u32) -> rustolonia::Result<()> {
        if self.tab != Some(tab) {
            self.count.set_text("")?;
        }
        self.tab = Some(tab);
        self.root.set_visible(true)?;
        self.input
            .focus_with_navigation_method_and_key_modifiers(NavigationMethod::Pointer, KeyModifiers::NONE)?;
        self.input.select_all()
    }

    pub fn close(&mut self) -> rustolonia::Result<()> {
        self.tab = None;
        self.root.set_visible(false)
    }

    /// Shows how the search goes: the selected match of `matches`.
    pub fn found(&self, matches: u32, active: u32) -> rustolonia::Result<()> {
        self.count.set_text(match_count(matches, active))
    }
}

/// What the find bar says of `matches` with the `active` one selected.
fn match_count(matches: u32, active: u32) -> String {
    match (matches, active) {
        (0, _) => "No results".to_owned(),
        (1, 0) => "1 match".to_owned(),
        // No match is selected before the first move to the next one.
        (_, 0) => format!("{matches} matches"),
        _ => format!("{active}/{matches}"),
    }
}

/// The downloads the server lists, in the order they came.
#[derive(Debug, Default)]
pub struct Downloads {
    list: BTreeMap<u32, NowBrowserDownloadStateMsg>,
    order: Vec<u32>,
}

impl Downloads {
    pub fn update(&mut self, download: NowBrowserDownloadStateMsg) {
        if !self.list.contains_key(&download.download_id) {
            self.order.push(download.download_id);
        }
        self.list.insert(download.download_id, download);
    }

    pub fn remove(&mut self, id: u32) {
        self.list.remove(&id);
        self.order.retain(|&listed| listed != id);
    }

    pub fn clear(&mut self) {
        self.list.clear();
        self.order.clear();
    }

    /// The downloads, newest first.
    pub fn newest(&self) -> impl Iterator<Item = &NowBrowserDownloadStateMsg> {
        self.order.iter().rev().filter_map(|id| self.list.get(id))
    }

    /// The downloads that ended, which the panel's Clear takes off the list.
    pub fn ended(&self) -> Vec<u32> {
        self.newest()
            .filter(|download| row(download).action == Some(Act::Remove))
            .map(|download| download.download_id)
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Whether any download is currently in progress, waiting, or paused.
    pub fn has_active(&self) -> bool {
        self.list.values().any(|download| {
            matches!(
                download.state,
                NowBrowserDownloadState::IN_PROGRESS
                    | NowBrowserDownloadState::WAITING
                    | NowBrowserDownloadState::PAUSED
            )
        })
    }
}

/// What a download's button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    Cancel,
    Remove,
    Pause,
    Resume,
}

impl Act {
    fn action(self) -> NowBrowserDownloadAction {
        match self {
            Act::Cancel => NowBrowserDownloadAction::CANCEL,
            Act::Remove => NowBrowserDownloadAction::REMOVE,
            Act::Pause => NowBrowserDownloadAction::PAUSE,
            Act::Resume => NowBrowserDownloadAction::RESUME,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Act::Cancel => "Cancel",
            Act::Remove => "Remove",
            Act::Pause => "Pause",
            Act::Resume => "Resume",
        }
    }
}

/// How the panel shows a download.
#[derive(Debug, PartialEq)]
struct Row {
    status: String,
    /// How much arrived, from 0 to 1, while it runs with a known size.
    progress: Option<f64>,
    action: Option<Act>,
    /// Pause a running download, or resume a paused one.
    pause: Option<Act>,
}

fn row(download: &NowBrowserDownloadStateMsg) -> Row {
    let total = download.known_total();
    let state = download.state;
    let status = if state == NowBrowserDownloadState::IN_PROGRESS {
        match total {
            Some(total) => format!("{} of {}", size_text(download.received), size_text(total)),
            None => size_text(download.received),
        }
    } else if state == NowBrowserDownloadState::WAITING {
        "Choose where to save it".to_owned()
    } else if state == NowBrowserDownloadState::PAUSED {
        match total {
            Some(total) => format!("Paused, {} of {}", size_text(download.received), size_text(total)),
            None => format!("Paused, {}", size_text(download.received)),
        }
    } else if state == NowBrowserDownloadState::COMPLETE {
        format!("Done, {}", size_text(total.unwrap_or(download.received)))
    } else if state == NowBrowserDownloadState::CANCELLED {
        "Cancelled".to_owned()
    } else {
        "Failed".to_owned()
    };
    let running = [
        NowBrowserDownloadState::IN_PROGRESS,
        NowBrowserDownloadState::WAITING,
        NowBrowserDownloadState::PAUSED,
    ]
    .contains(&state);
    #[expect(clippy::cast_precision_loss, reason = "a fraction for a progress bar")]
    let progress = total
        .filter(|&total| state == NowBrowserDownloadState::IN_PROGRESS && 0 < total)
        .map(|total| download.received.min(total) as f64 / total as f64);
    Row {
        status,
        progress,
        action: Some(if running { Act::Cancel } else { Act::Remove }),
        pause: if state == NowBrowserDownloadState::IN_PROGRESS {
            Some(Act::Pause)
        } else if state == NowBrowserDownloadState::PAUSED {
            Some(Act::Resume)
        } else {
            None
        },
    }
}

/// `bytes` as people read sizes.
fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    #[expect(clippy::cast_precision_loss, reason = "a size to one decimal")]
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;
    while 1024.0 <= size && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

/// Actions emitted by [`DownloadsPanel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadPanelAction {
    Server(u32, NowBrowserDownloadAction),
    ClearHistory,
}

/// One row of the downloads panel.
struct DownloadRow {
    root: StackPanel,
    name: TextBlock,
    status: TextBlock,
    bar: ProgressBar,
    open_file: Button,
    show_folder: Button,
    file_name: Rc<RefCell<String>>,
    button: Button,
    /// The download and what the button does to it.
    target: Target,
    pause: Button,
    pause_target: Target,
}

/// A download and what a row's button does to it.
type Target = Rc<Cell<Option<(u32, Act)>>>;

/// The downloads, in the page's top right corner below the toolbar.
pub struct DownloadsPanel {
    root: Border,
    theme_scope: ThemeVariantScope,
    title: TextBlock,
    rows: Vec<DownloadRow>,
    empty: TextBlock,
    clear: Button,
    /// The downloads the Clear button takes off the list.
    ended: Rc<RefCell<Vec<u32>>>,
    /// Explicit visibility controlled by the toolbar Downloads button / `Ctrl+J` / Close button.
    open: Rc<Cell<bool>>,
}

impl DownloadsPanel {
    /// Builds the panel, hidden; what the user asks of a download goes to `act`.
    pub fn new(scope: &AppScope, act: Rc<dyn Fn(DownloadPanelAction)>) -> rustolonia::Result<Self> {
        let title = text(14.0, INK)?;
        title.set_text("Downloads")?;
        title.set_font_weight(FontWeight::DemiBold)?;
        title.set_vertical_alignment(VerticalAlignment::Center)?;
        title.set_width(180.0)?;
        let folder = Button::new()?;
        folder.set_content_text("Folder")?;
        folder.set_tool_tip_tip("Open Downloads folder")?;
        folder.on_click(scope, move |()| {
            open_downloads_folder();
        })?;
        let clear = Button::new()?;
        clear.set_content_text("Clear")?;
        clear.set_tool_tip_tip("Clear finished downloads")?;
        let ended = Rc::new(RefCell::new(Vec::new()));
        {
            let act = Rc::clone(&act);
            let ended = Rc::clone(&ended);
            clear.on_click(scope, move |()| {
                for &id in ended.borrow().iter() {
                    act(DownloadPanelAction::Server(id, NowBrowserDownloadAction::REMOVE));
                }
                act(DownloadPanelAction::ClearHistory);
            })?;
        }
        let close = Button::new()?;
        close.set_content_text("\u{2715}")?;
        close.set_tool_tip_tip("Close")?;
        close.set_min_width(30.0)?;
        let open = Rc::new(Cell::new(false));
        let header = StackPanel::new()?;
        header.set_orientation(Orientation::Horizontal)?;
        header.set_spacing(6.0)?;
        header.children()?.add(title.clone())?;
        header.children()?.add(folder)?;
        header.children()?.add(clear.clone())?;
        header.children()?.add(close.clone())?;
        let empty = text(12.0, MUTED)?;
        empty.set_text("No downloads yet.")?;
        empty.set_visible(false)?;

        let list = StackPanel::new()?;
        list.set_orientation(Orientation::Vertical)?;
        list.set_spacing(10.0)?;
        list.children()?.add(empty.clone())?;

        let mut rows = Vec::with_capacity(DOWNLOAD_ROWS);
        for _ in 0..DOWNLOAD_ROWS {
            let name = text(13.0, INK)?;
            let status = text(12.0, MUTED)?;
            let bar = ProgressBar::new()?;
            bar.set_minimum(0.0)?;
            bar.set_maximum(1.0)?;
            bar.set_height(4.0)?;
            bar.set_min_height(4.0)?;
            let info = StackPanel::new()?;
            info.set_orientation(Orientation::Vertical)?;
            info.set_spacing(2.0)?;
            info.set_width(210.0)?;
            info.children()?.add(name.clone())?;
            info.children()?.add(status.clone())?;
            info.children()?.add(bar.clone())?;

            let file_name = Rc::new(RefCell::new(String::new()));
            let open_file = Button::new()?;
            open_file.set_content_text("Open")?;
            open_file.set_tool_tip_tip("Open downloaded file")?;
            open_file.set_min_width(54.0)?;
            open_file.set_vertical_alignment(VerticalAlignment::Center)?;
            {
                let file_name = Rc::clone(&file_name);
                open_file.on_click(scope, move |()| {
                    let fname = file_name.borrow().clone();
                    if !fname.is_empty() {
                        open_downloaded_file(&fname);
                    }
                })?;
            }

            let show_folder = Button::new()?;
            show_folder.set_content_text("Show")?;
            show_folder.set_tool_tip_tip("Show in folder")?;
            show_folder.set_min_width(54.0)?;
            show_folder.set_vertical_alignment(VerticalAlignment::Center)?;
            {
                let file_name = Rc::clone(&file_name);
                show_folder.on_click(scope, move |()| {
                    let fname = file_name.borrow().clone();
                    if !fname.is_empty() {
                        show_downloaded_file(&fname);
                    }
                })?;
            }

            let action_button = || -> rustolonia::Result<(Button, Target)> {
                let button = Button::new()?;
                button.set_min_width(60.0)?;
                button.set_vertical_alignment(VerticalAlignment::Center)?;
                let target: Target = Rc::new(Cell::new(None));
                let act = Rc::clone(&act);
                let clicked = Rc::clone(&target);
                button.on_click(scope, move |()| {
                    if let Some((id, what)) = clicked.get() {
                        act(DownloadPanelAction::Server(id, what.action()));
                    }
                })?;
                Ok((button, target))
            };
            let (pause, pause_target) = action_button()?;
            let (button, target) = action_button()?;
            let root = StackPanel::new()?;
            root.set_orientation(Orientation::Horizontal)?;
            root.set_spacing(6.0)?;
            root.children()?.add(info)?;
            root.children()?.add(open_file.clone())?;
            root.children()?.add(show_folder.clone())?;
            root.children()?.add(pause.clone())?;
            root.children()?.add(button.clone())?;
            root.set_visible(false)?;
            list.children()?.add(root.clone())?;
            rows.push(DownloadRow {
                root,
                name,
                status,
                bar,
                open_file,
                show_folder,
                file_name,
                button,
                target,
                pause,
                pause_target,
            });
        }

        let scroll = ScrollViewer::new()?;
        scroll.set_max_height(360.0)?;
        scroll.set_content(&list)?;

        let column = StackPanel::new()?;
        column.set_orientation(Orientation::Vertical)?;
        column.set_spacing(10.0)?;
        column.children()?.add(header)?;
        column.children()?.add(scroll)?;

        let (root, theme_scope) = card(&column, Thickness::uniform(14.0))?;
        root.set_horizontal_alignment(HorizontalAlignment::Right)?;
        {
            let root_ref = root.clone();
            let open_ref = Rc::clone(&open);
            close.on_click(scope, move |()| {
                open_ref.set(false);
                let _ = root_ref.set_visible(false);
            })?;
        }
        Ok(Self {
            root,
            theme_scope,
            title,
            rows,
            empty,
            clear,
            ended,
            open,
        })
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let (ink, muted, _, _, _, _) = theme_palette(theme);
        self.title.set_foreground(Some(Paint::from(ink)))?;
        self.empty.set_foreground(Some(Paint::from(muted)))?;
        for slot in &self.rows {
            slot.name.set_foreground(Some(Paint::from(ink)))?;
            slot.status.set_foreground(Some(Paint::from(muted)))?;
        }
        apply_card_theme(&self.root, &self.theme_scope, theme)
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    pub fn is_open(&self) -> bool {
        self.open.get()
    }

    /// Toggles the panel open or closed and refreshes its contents.
    pub fn toggle(&self, downloads: &Downloads, persisted: &[DownloadRecord]) -> rustolonia::Result<()> {
        let next = !self.open.get();
        self.open.set(next);
        self.render(downloads, persisted)
    }

    /// Closes the panel.
    pub fn close(&self) -> rustolonia::Result<()> {
        self.open.set(false);
        self.root.set_visible(false)
    }

    /// Refreshes the panel contents without forcibly popping it open on progress updates.
    pub fn show(&self, downloads: &Downloads, persisted: &[DownloadRecord]) -> rustolonia::Result<()> {
        self.render(downloads, persisted)
    }

    fn render(&self, downloads: &Downloads, persisted: &[DownloadRecord]) -> rustolonia::Result<()> {
        let mut live_names = HashSet::new();
        let mut slot_index = 0usize;

        for download in downloads.newest() {
            let Some(slot) = self.rows.get(slot_index) else {
                break;
            };
            live_names.insert(download.file_name.clone());
            let shown = row(download);
            let complete = download.state == NowBrowserDownloadState::COMPLETE;
            slot.name.set_text(&download.file_name)?;
            slot.status.set_text(&shown.status)?;
            slot.bar.set_visible(shown.progress.is_some())?;
            slot.bar.set_value(shown.progress.unwrap_or_default())?;
            *slot.file_name.borrow_mut() = download.file_name.clone();
            slot.open_file.set_visible(complete)?;
            slot.show_folder.set_visible(complete)?;
            for (button, target, what) in [
                (&slot.pause, &slot.pause_target, shown.pause),
                (&slot.button, &slot.target, shown.action),
            ] {
                match what {
                    Some(what) => {
                        button.set_content_text(what.label())?;
                        button.set_visible(true)?;
                        target.set(Some((download.download_id, what)));
                    }
                    None => {
                        button.set_visible(false)?;
                        target.set(None);
                    }
                }
            }
            slot.root.set_visible(true)?;
            slot_index += 1;
        }

        for record in persisted {
            if live_names.contains(&record.file_name) {
                continue;
            }
            let Some(slot) = self.rows.get(slot_index) else {
                break;
            };
            let complete = record.outcome == "completed";
            let status_text = match record.outcome.as_str() {
                "completed" => format!("Done, {}", size_text(record.total_bytes.max(record.received_bytes))),
                "cancelled" => "Cancelled".to_owned(),
                _ => "Failed".to_owned(),
            };
            slot.name.set_text(&record.file_name)?;
            slot.status.set_text(&status_text)?;
            slot.bar.set_visible(false)?;
            *slot.file_name.borrow_mut() = record.file_name.clone();
            slot.open_file.set_visible(complete)?;
            slot.show_folder.set_visible(complete)?;
            slot.pause.set_visible(false)?;
            slot.pause_target.set(None);
            slot.button.set_visible(false)?;
            slot.target.set(None);
            slot.root.set_visible(true)?;
            slot_index += 1;
        }

        for slot in &self.rows[slot_index..] {
            slot.target.set(None);
            slot.pause_target.set(None);
            slot.file_name.borrow_mut().clear();
            slot.root.set_visible(false)?;
        }

        let ended = downloads.ended();
        self.clear.set_visible(!ended.is_empty() || !persisted.is_empty())?;
        *self.ended.borrow_mut() = ended;
        self.empty.set_visible(slot_index == 0)?;
        self.root.set_visible(self.open.get())
    }
}

static DOWNLOADED_PATHS: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeMap<String, PathBuf>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));

/// Records the exact finalized local path for a DVC-pushed download (preserving collision suffixes like `(1)`).
pub fn register_downloaded_path(original_name: &str, final_path: PathBuf) {
    if let Ok(mut map) = DOWNLOADED_PATHS.lock() {
        if map.len() >= 128
            && let Some(first) = map.keys().next().cloned()
        {
            map.remove(&first);
        }
        map.insert(original_name.to_owned(), final_path);
    }
}

fn downloaded_file_path(file_name: &str) -> Option<PathBuf> {
    if let Ok(map) = DOWNLOADED_PATHS.lock()
        && let Some(path) = map.get(file_name)
        && path.exists()
    {
        return Some(path.clone());
    }
    let base = crate::session::download_dir().or_else(dirs::home_dir)?;
    // Use only the file name component so a server-supplied path cannot escape Downloads.
    let safe_name = std::path::Path::new(file_name).file_name()?;
    Some(base.join(safe_name))
}

/// Opens a completed downloaded file with the system's default application.
fn open_downloaded_file(file_name: &str) {
    let Some(path) = downloaded_file_path(file_name) else {
        open_downloads_folder();
        return;
    };
    if !path.exists() {
        open_downloads_folder();
        return;
    }
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::{PCWSTR, w};

        let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is NUL-terminated for the duration of `ShellExecuteW`, bypassing `cmd.exe` shell parsing.
        let _ = unsafe { ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), None, None, SW_SHOWNORMAL) };
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(&path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(&path).spawn();
}

/// Reveals a completed downloaded file in the system file manager.
fn show_downloaded_file(file_name: &str) {
    let Some(path) = downloaded_file_path(file_name) else {
        open_downloads_folder();
        return;
    };
    if !path.exists() {
        open_downloads_folder();
        return;
    }
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer")
        .arg(format!("/select,{}", path.display()))
        .spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg("-R").arg(&path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    open_downloads_folder();
}

/// Opens the user's Downloads directory in the system file manager.
fn open_downloads_folder() {
    let Some(dir) = crate::session::download_dir().or_else(dirs::home_dir) else {
        return;
    };
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(&dir).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(&dir).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(&dir).spawn();
}

/// The entries a history menu lists: their labels and how far each is from the current entry, nearest first.
pub fn history_entries(response: &NowBrowserTabHistoryRspMsg, button: HistoryButton) -> Vec<(String, i32)> {
    let Ok(current) = usize::try_from(response.current_index()) else {
        return Vec::new();
    };
    let entries = response.entries();
    let label = |index: usize| {
        let entry = &entries[index];
        let label = if entry.title.is_empty() {
            &entry.url
        } else {
            &entry.title
        };
        let offset = i32::try_from(index).unwrap_or(i32::MAX) - i32::try_from(current).unwrap_or(i32::MAX);
        (label.clone(), offset)
    };
    let is_visible_entry = |index: &usize| !entries[*index].url.eq_ignore_ascii_case("about:blank");
    match button {
        HistoryButton::Back => (0..current.min(entries.len()))
            .rev()
            .filter(is_visible_entry)
            .take(HISTORY_ENTRIES)
            .map(label)
            .collect(),
        HistoryButton::Forward => {
            if entries.is_empty() {
                Vec::new()
            } else {
                (current.saturating_add(1)..entries.len())
                    .filter(is_visible_entry)
                    .take(HISTORY_ENTRIES)
                    .map(label)
                    .collect()
            }
        }
    }
}

/// The top right corner of the page, below the chrome: the find bar over the downloads, as Chrome places its find
/// bar and download bubble, clear of the server's file panel at the bottom.
pub struct Corner {
    root: StackPanel,
}

impl Corner {
    pub fn new(find: &FindBar, downloads: &DownloadsPanel) -> rustolonia::Result<Self> {
        let root = StackPanel::new()?;
        root.set_spacing(8.0)?;
        root.set_horizontal_alignment(HorizontalAlignment::Right)?;
        root.set_vertical_alignment(VerticalAlignment::Top)?;
        root.children()?.add(find.root().clone())?;
        root.children()?.add(downloads.root().clone())?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &StackPanel {
        &self.root
    }

    /// Keeps the corner below the chrome, `top` device-independent pixels from the window's top.
    pub fn place(&self, top: f64) -> rustolonia::Result<()> {
        self.root.set_margin(Thickness::new(16.0, top + 8.0, 16.0, 16.0))
    }
}

/// The menu of the back or forward button: the entries that way in the active tab's history.
pub struct HistoryMenu {
    flyout: MenuFlyout,
    items: Vec<(MenuItem, Rc<Cell<i32>>)>,
}

impl HistoryMenu {
    /// Builds the menu, closed; the offset of the entry the user picks goes to `picked`.
    pub fn new(scope: &AppScope, picked: Rc<dyn Fn(i32)>) -> rustolonia::Result<Self> {
        let flyout = MenuFlyout::new()?;
        flyout.set_placement(PlacementMode::Pointer)?;
        let mut items = Vec::with_capacity(HISTORY_ENTRIES);
        for _ in 0..HISTORY_ENTRIES {
            let item = MenuItem::new()?;
            let offset = Rc::new(Cell::new(0));
            {
                let picked = Rc::clone(&picked);
                let offset = Rc::clone(&offset);
                item.on_click(scope, move |()| picked(offset.get()))?;
            }
            flyout.items()?.add(item.clone())?;
            items.push((item, offset));
        }
        Ok(Self { flyout, items })
    }

    /// Opens the menu with `entries` at the pointer over `anchor`.
    pub fn open(&self, anchor: &impl AsControl, entries: &[(String, i32)]) -> rustolonia::Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        for (index, (item, offset)) in self.items.iter().enumerate() {
            match entries.get(index) {
                Some((label, entry)) => {
                    item.set_header(label.as_str())?;
                    offset.set(*entry);
                    item.set_visible(true)?;
                }
                None => item.set_visible(false)?,
            }
        }
        self.flyout.show_at_with_control(anchor)
    }

    /// Opens a read-only single-entry menu whose text wraps within `max_width` DIPs.
    pub fn open_wrapped(&self, anchor: &impl AsControl, text: &str, max_width: f64) -> rustolonia::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        for (index, (item, offset)) in self.items.iter().enumerate() {
            if index == 0 {
                let block = TextBlock::new()?;
                block.set_text(text)?;
                block.set_max_width(max_width)?;
                block.set_text_wrapping(TextWrapping::Wrap)?;
                item.set_header(&block)?;
                offset.set(0);
                item.set_visible(true)?;
            } else {
                item.set_visible(false)?;
            }
        }
        self.flyout.show_at_with_control(anchor)
    }
}

/// Maximum number of items rendered per level in a native page context menu.
const CONTEXT_MENU_SLOTS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContextMenuAction {
    Select(u32),
    EnterSubmenu(u32),
    Back,
}

struct ContextMenuSlot {
    separator: Border,
    button: Button,
    label: TextBlock,
    action: Rc<Cell<Option<ContextMenuAction>>>,
}

/// Items belonging to `parent_id` (`0` for root) in display order.
fn menu_level_items(items: &[NowBrowserPopupItem], parent_id: u32) -> Vec<&NowBrowserPopupItem> {
    items.iter().filter(|item| item.parent_id == parent_id).collect()
}

fn render_context_menu_level(
    slots: &[ContextMenuSlot],
    items: &[NowBrowserPopupItem],
    parent_id: u32,
) -> rustolonia::Result<usize> {
    let mut shown = 0usize;
    if parent_id != 0
        && let Some(slot) = slots.get(shown)
    {
        slot.separator.set_visible(false)?;
        slot.label.set_text("\u{2039} Back")?;
        slot.button.set_opacity(1.0)?;
        slot.button.set_hit_test_visible(true)?;
        slot.button.set_visible(true)?;
        slot.action.set(Some(ContextMenuAction::Back));
        shown += 1;
    }
    for item in menu_level_items(items, parent_id) {
        let Some(slot) = slots.get(shown) else {
            break;
        };
        if item.item_type == NowBrowserPopupItemType::SEPARATOR {
            slot.separator.set_visible(true)?;
            slot.button.set_visible(false)?;
            slot.action.set(None);
        } else {
            let checked = item.flags.contains(NowBrowserPopupItemFlags::CHECKED);
            let enabled = item.flags.contains(NowBrowserPopupItemFlags::ENABLED);
            let is_submenu = item.item_type == NowBrowserPopupItemType::SUBMENU;
            let prefix = if checked { "\u{2713} " } else { "" };
            let suffix = if is_submenu { "  \u{25B8}" } else { "" };
            let text = if item.accelerator.is_empty() {
                format!("{prefix}{}{suffix}", item.label)
            } else {
                format!("{prefix}{}    {}{suffix}", item.label, item.accelerator)
            };
            slot.separator.set_visible(false)?;
            slot.label.set_text(&text)?;
            slot.button.set_opacity(if enabled { 1.0 } else { 0.45 })?;
            slot.button.set_hit_test_visible(enabled)?;
            slot.button.set_visible(true)?;
            let action = if !enabled {
                None
            } else if is_submenu {
                Some(ContextMenuAction::EnterSubmenu(item.item_id))
            } else {
                Some(ContextMenuAction::Select(item.item_id))
            };
            slot.action.set(action);
        }
        shown += 1;
    }
    for slot in &slots[shown..] {
        slot.separator.set_visible(false)?;
        slot.button.set_visible(false)?;
        slot.action.set(None);
    }
    Ok(shown)
}

/// Native page context menu rendered for `NOW_BROWSER_POPUP_SHOW_MSG` (`CONTEXT_MENU`), including nested submenus.
///
/// Always reports either `Some(item_id)` on selection or `None` on backdrop click / Escape so the server's CEF
/// context-menu callback is never left dangling.
pub struct PageContextMenu {
    root: Panel,
    menu: Border,
    theme_scope: ThemeVariantScope,
    slots: Rc<Vec<ContextMenuSlot>>,
    items: Rc<RefCell<Vec<NowBrowserPopupItem>>>,
    parent_stack: Rc<RefCell<Vec<u32>>>,
    active_popup: Rc<Cell<Option<u32>>>,
}

impl PageContextMenu {
    pub fn new(scope: &AppScope, on_result: Rc<dyn Fn(u32, Option<u32>)>) -> rustolonia::Result<Self> {
        let root = Panel::new()?;
        root.set_visible(false)?;
        let active_popup: Rc<Cell<Option<u32>>> = Rc::new(Cell::new(None));
        let items: Rc<RefCell<Vec<NowBrowserPopupItem>>> = Rc::new(RefCell::new(Vec::new()));
        let parent_stack: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));

        let backdrop = Button::new()?;
        backdrop.set_horizontal_alignment(HorizontalAlignment::Stretch)?;
        backdrop.set_vertical_alignment(VerticalAlignment::Stretch)?;
        backdrop.set_background(Some(Paint::from(Color::argb(0, 0, 0, 0))))?;
        backdrop.set_border_thickness(Thickness::uniform(0.0))?;
        backdrop.set_corner_radius(CornerRadius::uniform(0.0))?;
        {
            let root_ref = root.clone();
            let active = Rc::clone(&active_popup);
            let items = Rc::clone(&items);
            let parent_stack = Rc::clone(&parent_stack);
            let on_result = Rc::clone(&on_result);
            backdrop.on_click(scope, move |()| {
                let _ = root_ref.set_visible(false);
                items.borrow_mut().clear();
                parent_stack.borrow_mut().clear();
                if let Some(popup_id) = active.take() {
                    on_result(popup_id, None);
                }
            })?;
        }
        root.children()?.add(backdrop)?;

        let list = StackPanel::new()?;
        list.set_orientation(Orientation::Vertical)?;
        list.set_spacing(2.0)?;
        list.set_min_width(180.0)?;
        list.set_max_width(320.0)?;

        let mut raw_slots = Vec::with_capacity(CONTEXT_MENU_SLOTS);
        for _ in 0..CONTEXT_MENU_SLOTS {
            let separator = Border::new()?;
            separator.set_height(1.0)?;
            separator.set_margin(Thickness::new(6.0, 4.0, 6.0, 4.0))?;
            separator.set_background(Some(Paint::from(Color::rgb(0xD0, 0xD0, 0xD0))))?;
            separator.set_visible(false)?;

            let label = text(13.0, INK)?;
            label.set_horizontal_alignment(HorizontalAlignment::Left)?;

            let button = Button::new()?;
            button.set_content(&label)?;
            button.set_horizontal_alignment(HorizontalAlignment::Stretch)?;
            button.set_padding(Thickness::new(10.0, 5.0, 10.0, 5.0))?;
            button.set_background(Some(Paint::from(Color::argb(0, 0, 0, 0))))?;
            button.set_border_thickness(Thickness::uniform(0.0))?;
            button.set_visible(false)?;

            list.children()?.add(separator.clone())?;
            list.children()?.add(button.clone())?;
            raw_slots.push(ContextMenuSlot {
                separator,
                button,
                label,
                action: Rc::new(Cell::new(None)),
            });
        }
        let slots = Rc::new(raw_slots);
        for slot in slots.iter() {
            let root_ref = root.clone();
            let active = Rc::clone(&active_popup);
            let slots_ref = Rc::clone(&slots);
            let items_ref = Rc::clone(&items);
            let stack_ref = Rc::clone(&parent_stack);
            let action_cell = Rc::clone(&slot.action);
            let on_result = Rc::clone(&on_result);
            slot.button.on_click(scope, move |()| match action_cell.get() {
                Some(ContextMenuAction::Select(item_id)) => {
                    if let Some(popup_id) = active.take() {
                        let _ = root_ref.set_visible(false);
                        items_ref.borrow_mut().clear();
                        stack_ref.borrow_mut().clear();
                        on_result(popup_id, Some(item_id));
                    }
                }
                Some(ContextMenuAction::EnterSubmenu(submenu_id)) => {
                    stack_ref.borrow_mut().push(submenu_id);
                    let _ = render_context_menu_level(&slots_ref, &items_ref.borrow(), submenu_id);
                }
                Some(ContextMenuAction::Back) => {
                    let parent = {
                        let mut stack = stack_ref.borrow_mut();
                        stack.pop();
                        stack.last().copied().unwrap_or(0)
                    };
                    let _ = render_context_menu_level(&slots_ref, &items_ref.borrow(), parent);
                }
                None => {}
            })?;
        }

        let (menu, theme_scope) = card(&list, Thickness::uniform(6.0))?;
        menu.set_horizontal_alignment(HorizontalAlignment::Left)?;
        menu.set_vertical_alignment(VerticalAlignment::Top)?;
        menu.set_visible(true)?;
        root.children()?.add(menu.clone())?;

        Ok(Self {
            root,
            menu,
            theme_scope,
            slots,
            items,
            parent_stack,
            active_popup,
        })
    }

    pub fn root(&self) -> &Panel {
        &self.root
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let (ink, _, _, _, border, _) = theme_palette(theme);
        for slot in self.slots.iter() {
            slot.label.set_foreground(Some(Paint::from(ink)))?;
            slot.separator.set_background(Some(Paint::from(border)))?;
        }
        apply_card_theme(&self.menu, &self.theme_scope, theme)
    }

    /// Shows the context menu at `(x_dip, y_dip)`. Returns `Ok(false)` when no top-level items were rendered
    /// (caller is responsible for notifying the server with a cancelled popup response).
    pub fn show(
        &self,
        popup: &NowBrowserPopupShowMsg,
        x_dip: f64,
        y_dip: f64,
        window_w_dip: f64,
        window_h_dip: f64,
    ) -> rustolonia::Result<bool> {
        *self.items.borrow_mut() = popup.items.clone();
        self.parent_stack.borrow_mut().clear();
        let shown = render_context_menu_level(&self.slots, &popup.items, 0)?;
        if shown == 0 {
            self.hide()?;
            return Ok(false);
        }
        #[expect(clippy::cast_precision_loss, reason = "menu item count is <= 32")]
        let est_height = (shown as f64 * 30.0 + 16.0).min(window_h_dip - 16.0).max(40.0);
        let left = x_dip.clamp(8.0, (window_w_dip - 220.0).max(8.0));
        let top = y_dip.clamp(8.0, (window_h_dip - est_height).max(8.0));
        self.menu.set_margin(Thickness::new(left, top, 8.0, 8.0))?;
        self.active_popup.set(Some(popup.popup_id));
        self.root.set_visible(true)?;
        Ok(true)
    }

    pub fn hide(&self) -> rustolonia::Result<()> {
        self.active_popup.set(None);
        self.items.borrow_mut().clear();
        self.parent_stack.borrow_mut().clear();
        self.root.set_visible(false)
    }

    pub fn hide_if(&self, popup_id: u32) -> rustolonia::Result<()> {
        if self.active_popup.get() == Some(popup_id) {
            self.hide()?;
        }
        Ok(())
    }

    /// Dismisses an active menu (e.g. on Escape) without invoking `on_result` so callers holding shared state locks
    /// do not re-enter them; returns the dismissed `popup_id` when a menu was open.
    pub fn dismiss(&self) -> rustolonia::Result<Option<u32>> {
        let Some(popup_id) = self.active_popup.take() else {
            return Ok(None);
        };
        self.items.borrow_mut().clear();
        self.parent_stack.borrow_mut().clear();
        self.root.set_visible(false)?;
        Ok(Some(popup_id))
    }
}

/// Formats active media/sensor indicators for the trusted chrome badge.
pub fn indicator_summary(indicators: NowBrowserIndicators, origin: &str) -> Option<String> {
    let mut parts = Vec::new();
    if indicators.contains(NowBrowserIndicators::CAMERA) {
        parts.push("Camera");
    }
    if indicators.contains(NowBrowserIndicators::MICROPHONE) {
        parts.push("Microphone");
    }
    if indicators.contains(NowBrowserIndicators::SCREEN_CAPTURE) {
        parts.push("Screen");
    }
    if indicators.contains(NowBrowserIndicators::LOCATION) {
        parts.push("Location");
    }
    if indicators.contains(NowBrowserIndicators::DEVICE) {
        parts.push("Device");
    }
    if indicators.contains(NowBrowserIndicators::MIDI) {
        parts.push("MIDI");
    }
    if indicators.contains(NowBrowserIndicators::CAPTURED) {
        parts.push("Captured");
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join(" \u{00B7} ");
    if origin.is_empty() {
        Some(format!("{joined} active"))
    } else {
        Some(format!("{joined} active \u{2014} {origin}"))
    }
}

/// Non-interactive trusted indicator pill showing active camera, microphone, or location access for the active tab.
pub struct IndicatorBadge {
    root: Border,
    text: TextBlock,
}

impl IndicatorBadge {
    pub fn new() -> rustolonia::Result<Self> {
        let text = text(12.0, Color::rgb(0xFF, 0xFF, 0xFF))?;
        text.set_font_weight(FontWeight::DemiBold)?;
        let root = Border::new()?;
        root.set_child(&text)?;
        root.set_padding(Thickness::new(10.0, 4.0, 10.0, 4.0))?;
        root.set_corner_radius(CornerRadius::uniform(12.0))?;
        root.set_background(Some(Paint::from(Color::argb(0xE8, 0xC5, 0x22, 0x1F))))?;
        root.set_box_shadow("0 2 8 0 #40000000")?;
        root.set_horizontal_alignment(HorizontalAlignment::Left)?;
        root.set_vertical_alignment(VerticalAlignment::Top)?;
        root.set_hit_test_visible(false)?;
        root.set_visible(false)?;
        Ok(Self { root, text })
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    pub fn show(&self, summary: Option<&str>, top_dip: f64) -> rustolonia::Result<()> {
        self.root.set_margin(Thickness::new(16.0, top_dip + 8.0, 16.0, 8.0))?;
        if let Some(summary) = summary {
            self.text.set_text(summary)?;
        }
        self.root.set_visible(summary.is_some())
    }
}

/// Schemes forbidden for `NOW_BROWSER_OPEN_EXTERNAL_REQ_MSG` handoff per the NOW-BROWSER specification.
const FORBIDDEN_EXTERNAL_SCHEMES: &[&str] = &[
    "http",
    "https",
    "javascript",
    "data",
    "blob",
    "filesystem",
    "file",
    "vbscript",
    "ms-msdt",
    "search-ms",
    "ms-appinstaller",
    "chrome",
    "devtools",
    "about",
    "view-source",
    "ws",
    "wss",
];

/// Validates that `url` uses a syntactically valid custom external scheme allowed for local OS handoff.
pub fn is_safe_external_url(url: &str) -> bool {
    if url.is_empty() || url.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    if scheme.is_empty() || rest.is_empty() {
        return false;
    }
    let mut bytes = scheme.bytes();
    if !bytes.next().is_some_and(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) {
        return false;
    }
    let lower = scheme.to_ascii_lowercase();
    !FORBIDDEN_EXTERNAL_SCHEMES.contains(&lower.as_str())
}

/// Validates that `url` is safe for local OS handoff of `kind`:
/// - `EXTERNAL_PROTOCOL`: custom non-web protocol scheme (rejecting `http`, `https`, `file`, `javascript`, etc.).
/// - `CLIENT_BROWSER`: strictly `http://` or `https://` with no control characters.
pub fn is_safe_handoff_url(kind: NowBrowserExternalKind, url: &str) -> bool {
    if kind == NowBrowserExternalKind::CLIENT_BROWSER {
        if url.is_empty() || url.chars().any(char::is_control) {
            return false;
        }
        let Some((scheme, rest)) = url.split_once("://") else {
            return false;
        };
        return !rest.is_empty() && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"));
    }
    is_safe_external_url(url)
}

/// Launches a validated handoff URL with the local OS handler or default browser.
pub fn launch_handoff_url(kind: NowBrowserExternalKind, url: &str) -> bool {
    if !is_safe_handoff_url(kind, url) {
        return false;
    }
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::{PCWSTR, w};

        let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is NUL-terminated for the duration of `ShellExecuteW`, and `url` was validated by
        // `is_safe_handoff_url` for the negotiated `kind`.
        let result = unsafe { ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), None, None, SW_SHOWNORMAL) };
        (result.0 as isize) > 32
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).spawn().is_ok()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open").arg(url).spawn().is_ok()
    }
}

/// Confirmation card for `NOW_BROWSER_OPEN_EXTERNAL_REQ_MSG` before handing a link to a local application or browser.
pub struct ExternalHandoffCard {
    root: Border,
    theme_scope: ThemeVariantScope,
    title: TextBlock,
    detail: TextBlock,
    open_button: Button,
    pending: Rc<RefCell<Option<(u32, NowBrowserExternalKind, String)>>>,
}

impl ExternalHandoffCard {
    pub fn new(
        scope: &AppScope,
        on_decision: Rc<dyn Fn(u32, NowBrowserExternalKind, String, bool)>,
    ) -> rustolonia::Result<Self> {
        let title = text(14.0, INK)?;
        title.set_font_weight(FontWeight::DemiBold)?;
        let detail = text(12.0, MUTED)?;
        detail.set_text_wrapping(TextWrapping::Wrap)?;
        detail.set_max_width(420.0)?;

        let pending: Rc<RefCell<Option<(u32, NowBrowserExternalKind, String)>>> = Rc::new(RefCell::new(None));

        let cancel = Button::new()?;
        cancel.set_content_text("Cancel")?;
        let open = Button::new()?;
        open.set_content_text("Open application")?;

        let buttons = StackPanel::new()?;
        buttons.set_orientation(Orientation::Horizontal)?;
        buttons.set_spacing(8.0)?;
        buttons.set_horizontal_alignment(HorizontalAlignment::Right)?;
        buttons.children()?.add(cancel.clone())?;
        buttons.children()?.add(open.clone())?;

        let column = StackPanel::new()?;
        column.set_orientation(Orientation::Vertical)?;
        column.set_spacing(8.0)?;
        column.set_max_width(440.0)?;
        column.children()?.add(title.clone())?;
        column.children()?.add(detail.clone())?;
        column.children()?.add(buttons)?;

        let (root, theme_scope) = card(&column, Thickness::uniform(14.0))?;
        root.set_horizontal_alignment(HorizontalAlignment::Center)?;
        root.set_vertical_alignment(VerticalAlignment::Top)?;

        {
            let root_ref = root.clone();
            let pending = Rc::clone(&pending);
            let on_decision = Rc::clone(&on_decision);
            cancel.on_click(scope, move |()| {
                let _ = root_ref.set_visible(false);
                if let Some((request_id, kind, url)) = pending.borrow_mut().take() {
                    on_decision(request_id, kind, url, false);
                }
            })?;
        }
        {
            let root_ref = root.clone();
            let pending = Rc::clone(&pending);
            let on_decision = Rc::clone(&on_decision);
            open.on_click(scope, move |()| {
                let _ = root_ref.set_visible(false);
                if let Some((request_id, kind, url)) = pending.borrow_mut().take() {
                    on_decision(request_id, kind, url, true);
                }
            })?;
        }

        Ok(Self {
            root,
            theme_scope,
            title,
            detail,
            open_button: open,
            pending,
        })
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let (ink, muted, _, _, _, _) = theme_palette(theme);
        self.title.set_foreground(Some(Paint::from(ink)))?;
        self.detail.set_foreground(Some(Paint::from(muted)))?;
        apply_card_theme(&self.root, &self.theme_scope, theme)
    }

    /// Shows a handoff confirmation card; returns any replaced pending `request_id` without invoking `on_decision`.
    pub fn show(&self, request: &NowBrowserOpenExternalReqMsg, top_dip: f64) -> rustolonia::Result<Option<u32>> {
        let replaced = self.pending.borrow_mut().take().map(|(id, _, _)| id);
        let site = if request.origin.display.is_empty() {
            "This page"
        } else {
            &request.origin.display
        };
        if request.kind == NowBrowserExternalKind::CLIENT_BROWSER {
            self.title.set_text("Open link in local browser?")?;
            self.detail.set_text(format!(
                "Open this link from {site} in your local browser:\n{}",
                request.url
            ))?;
            self.open_button.set_content_text("Open in browser")?;
        } else {
            let scheme = request.url.split(':').next().unwrap_or("external");
            self.title.set_text(format!("Open {scheme}: link?"))?;
            self.detail.set_text(format!(
                "{site} wants to open an external application:\n{}",
                request.url
            ))?;
            self.open_button.set_content_text("Open application")?;
        }
        self.root.set_margin(Thickness::new(16.0, top_dip + 12.0, 16.0, 16.0))?;
        *self.pending.borrow_mut() = Some((request.request_id, request.kind, request.url.clone()));
        self.root.set_visible(true)?;
        Ok(replaced)
    }

    pub fn clear(&self) -> rustolonia::Result<()> {
        *self.pending.borrow_mut() = None;
        self.root.set_visible(false)
    }

    /// Dismisses an active handoff card without invoking `on_decision`; returns the dismissed `request_id`.
    pub fn dismiss(&self) -> rustolonia::Result<Option<u32>> {
        let Some((request_id, _, _)) = self.pending.borrow_mut().take() else {
            return Ok(None);
        };
        self.root.set_visible(false)?;
        Ok(Some(request_id))
    }
}

/// Confirmation card for `NOW_BROWSER_CRED_SAVE_REQ_MSG` (Save / Never / Not now).
pub struct CredSaveCard {
    root: Border,
    theme_scope: ThemeVariantScope,
    title: TextBlock,
    detail: TextBlock,
    pending: Rc<RefCell<Option<now_browser_pdu::NowBrowserCredSaveReqMsg>>>,
}

impl CredSaveCard {
    pub fn new(
        scope: &AppScope,
        on_decision: Rc<dyn Fn(now_browser_pdu::NowBrowserCredSaveReqMsg, now_browser_pdu::NowBrowserDecision, bool)>,
    ) -> rustolonia::Result<Self> {
        let title = text(14.0, INK)?;
        title.set_font_weight(FontWeight::DemiBold)?;
        let detail = text(12.0, MUTED)?;
        detail.set_text_wrapping(TextWrapping::Wrap)?;
        detail.set_max_width(420.0)?;

        let pending: Rc<RefCell<Option<now_browser_pdu::NowBrowserCredSaveReqMsg>>> = Rc::new(RefCell::new(None));

        let never_btn = Button::new()?;
        never_btn.set_content_text("Never")?;
        let dismiss_btn = Button::new()?;
        dismiss_btn.set_content_text("Not now")?;
        let save_btn = Button::new()?;
        save_btn.set_content_text("Save password")?;

        let buttons = StackPanel::new()?;
        buttons.set_orientation(Orientation::Horizontal)?;
        buttons.set_spacing(8.0)?;
        buttons.set_horizontal_alignment(HorizontalAlignment::Right)?;
        buttons.children()?.add(never_btn.clone())?;
        buttons.children()?.add(dismiss_btn.clone())?;
        buttons.children()?.add(save_btn.clone())?;

        let column = StackPanel::new()?;
        column.set_orientation(Orientation::Vertical)?;
        column.set_spacing(8.0)?;
        column.set_max_width(440.0)?;
        column.children()?.add(title.clone())?;
        column.children()?.add(detail.clone())?;
        column.children()?.add(buttons)?;

        let (root, theme_scope) = card(&column, Thickness::uniform(14.0))?;
        root.set_horizontal_alignment(HorizontalAlignment::Center)?;
        root.set_vertical_alignment(VerticalAlignment::Top)?;

        {
            let root_ref = root.clone();
            let pending = Rc::clone(&pending);
            let on_decision = Rc::clone(&on_decision);
            never_btn.on_click(scope, move |()| {
                let _ = root_ref.set_visible(false);
                if let Some(req) = pending.borrow_mut().take() {
                    on_decision(req, now_browser_pdu::NowBrowserDecision::Deny, true);
                }
            })?;
        }
        {
            let root_ref = root.clone();
            let pending = Rc::clone(&pending);
            let on_decision = Rc::clone(&on_decision);
            dismiss_btn.on_click(scope, move |()| {
                let _ = root_ref.set_visible(false);
                if let Some(req) = pending.borrow_mut().take() {
                    on_decision(req, now_browser_pdu::NowBrowserDecision::Dismiss, false);
                }
            })?;
        }
        {
            let root_ref = root.clone();
            let pending = Rc::clone(&pending);
            let on_decision = Rc::clone(&on_decision);
            save_btn.on_click(scope, move |()| {
                let _ = root_ref.set_visible(false);
                if let Some(req) = pending.borrow_mut().take() {
                    on_decision(req, now_browser_pdu::NowBrowserDecision::Allow, false);
                }
            })?;
        }

        Ok(Self {
            root,
            theme_scope,
            title,
            detail,
            pending,
        })
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let (ink, muted, _, _, _, _) = theme_palette(theme);
        self.title.set_foreground(Some(Paint::from(ink)))?;
        self.detail.set_foreground(Some(Paint::from(muted)))?;
        apply_card_theme(&self.root, &self.theme_scope, theme)
    }

    /// Shows a credential save confirmation card; returns any replaced pending request without invoking `on_decision`.
    pub fn show(
        &self,
        request: now_browser_pdu::NowBrowserCredSaveReqMsg,
        top_dip: f64,
    ) -> rustolonia::Result<Option<now_browser_pdu::NowBrowserCredSaveReqMsg>> {
        let replaced = self.pending.borrow_mut().replace(request.clone());
        let site = if request.origin.display.is_empty() {
            &request.origin.serialized
        } else {
            &request.origin.display
        };
        let heading = if request.update {
            format!("Update password for {site}?")
        } else {
            format!("Save password for {site}?")
        };
        let user_line = if request.username.is_empty() {
            "Save this password to your local browser profile?".to_owned()
        } else {
            format!("Username: {}", request.username)
        };
        self.title.set_text(&heading)?;
        self.detail.set_text(&user_line)?;
        self.root.set_margin(Thickness::new(16.0, top_dip + 12.0, 16.0, 16.0))?;
        self.root.set_visible(true)?;
        Ok(replaced)
    }

    pub fn clear(&self) -> rustolonia::Result<()> {
        *self.pending.borrow_mut() = None;
        self.root.set_visible(false)
    }

    /// Dismisses an active save-password card without invoking `on_decision`; returns the dismissed `request_id`.
    pub fn dismiss(&self) -> rustolonia::Result<Option<u32>> {
        let Some(req) = self.pending.borrow_mut().take() else {
            return Ok(None);
        };
        self.root.set_visible(false)?;
        Ok(Some(req.request_id))
    }
}

/// Floating web notification toast shown in the bottom-right corner for `NOW_BROWSER_NOTIFICATION_SHOW_MSG`.
pub struct NotificationToast {
    root: Border,
    theme_scope: ThemeVariantScope,
    origin: TextBlock,
    title: TextBlock,
    body: TextBlock,
    active: Rc<Cell<Option<(NowGuid, u32)>>>,
}

impl NotificationToast {
    /// Builds the toast, hidden; `on_action(id, tab_id, clicked)` fires with `clicked = true` when the user clicks
    /// the toast and `clicked = false` when the user dismisses it.
    pub fn new(scope: &AppScope, on_action: Rc<dyn Fn(NowGuid, u32, bool)>) -> rustolonia::Result<Self> {
        let origin = text(11.0, MUTED)?;
        let title = text(13.0, INK)?;
        title.set_font_weight(FontWeight::DemiBold)?;
        let body = text(12.0, MUTED)?;
        body.set_text_wrapping(TextWrapping::Wrap)?;
        body.set_max_width(300.0)?;

        let active: Rc<Cell<Option<(NowGuid, u32)>>> = Rc::new(Cell::new(None));

        let close = Button::new()?;
        close.set_content_text("\u{2715}")?;
        close.set_tool_tip_tip("Dismiss")?;
        close.set_min_width(28.0)?;

        let header = StackPanel::new()?;
        header.set_orientation(Orientation::Horizontal)?;
        header.set_spacing(8.0)?;
        origin.set_width(260.0)?;
        origin.set_vertical_alignment(VerticalAlignment::Center)?;
        header.children()?.add(origin.clone())?;
        header.children()?.add(close.clone())?;

        let content_col = StackPanel::new()?;
        content_col.set_orientation(Orientation::Vertical)?;
        content_col.set_spacing(3.0)?;
        content_col.children()?.add(title.clone())?;
        content_col.children()?.add(body.clone())?;

        let click_body = Button::new()?;
        click_body.set_content(&content_col)?;
        click_body.set_horizontal_alignment(HorizontalAlignment::Stretch)?;
        click_body.set_background(Some(Paint::from(Color::argb(0, 0, 0, 0))))?;
        click_body.set_border_thickness(Thickness::uniform(0.0))?;
        click_body.set_padding(Thickness::uniform(2.0))?;

        let column = StackPanel::new()?;
        column.set_orientation(Orientation::Vertical)?;
        column.set_spacing(4.0)?;
        column.set_max_width(320.0)?;
        column.children()?.add(header)?;
        column.children()?.add(click_body.clone())?;

        let (root, theme_scope) = card(&column, Thickness::uniform(12.0))?;
        root.set_horizontal_alignment(HorizontalAlignment::Right)?;
        root.set_vertical_alignment(VerticalAlignment::Bottom)?;
        root.set_margin(Thickness::new(16.0, 16.0, 16.0, 16.0))?;

        {
            let root_ref = root.clone();
            let active = Rc::clone(&active);
            let on_action = Rc::clone(&on_action);
            close.on_click(scope, move |()| {
                let _ = root_ref.set_visible(false);
                if let Some((id, tab_id)) = active.take() {
                    on_action(id, tab_id, false);
                }
            })?;
        }
        {
            let root_ref = root.clone();
            let active = Rc::clone(&active);
            let on_action = Rc::clone(&on_action);
            click_body.on_click(scope, move |()| {
                let _ = root_ref.set_visible(false);
                if let Some((id, tab_id)) = active.take() {
                    on_action(id, tab_id, true);
                }
            })?;
        }

        Ok(Self {
            root,
            theme_scope,
            origin,
            title,
            body,
            active,
        })
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let (ink, muted, _, _, _, _) = theme_palette(theme);
        self.origin.set_foreground(Some(Paint::from(muted)))?;
        self.title.set_foreground(Some(Paint::from(ink)))?;
        self.body.set_foreground(Some(Paint::from(muted)))?;
        apply_card_theme(&self.root, &self.theme_scope, theme)
    }

    pub fn show(&self, msg: &NowBrowserNotificationShowMsg) -> rustolonia::Result<()> {
        let site = if msg.origin.display.is_empty() {
            "Notification"
        } else {
            &msg.origin.display
        };
        self.origin.set_text(site)?;
        self.title.set_text(&msg.title)?;
        self.body.set_text(&msg.body)?;
        self.body.set_visible(!msg.body.is_empty())?;
        self.active.set(Some((msg.notification_id, msg.tab_id)));
        self.root.set_visible(true)
    }

    pub fn close_if(&self, id: NowGuid) -> rustolonia::Result<()> {
        if self.active.get().is_some_and(|(shown, _)| shown == id) {
            self.clear()?;
        }
        Ok(())
    }

    pub fn clear(&self) -> rustolonia::Result<()> {
        self.active.set(None);
        self.root.set_visible(false)
    }
}

/// Centered recovery card displayed over the page when the active tab has `NOW_BROWSER_TAB_FLAG_CRASHED`.
pub struct CrashedTabCard {
    root: Border,
    theme_scope: ThemeVariantScope,
    title: TextBlock,
    detail: TextBlock,
}

impl CrashedTabCard {
    pub fn new(scope: &AppScope, on_reload: Rc<dyn Fn()>) -> rustolonia::Result<Self> {
        let title = text(16.0, INK)?;
        title.set_text("This tab has crashed")?;
        title.set_font_weight(FontWeight::DemiBold)?;
        let detail = text(13.0, MUTED)?;
        detail.set_text("The page stopped responding unexpectedly. Reload the tab to try again.")?;
        detail.set_text_wrapping(TextWrapping::Wrap)?;
        detail.set_max_width(360.0)?;

        let reload = Button::new()?;
        reload.set_content_text("Reload tab")?;
        reload.set_horizontal_alignment(HorizontalAlignment::Right)?;
        reload.on_click(scope, move |()| on_reload())?;

        let column = StackPanel::new()?;
        column.set_orientation(Orientation::Vertical)?;
        column.set_spacing(10.0)?;
        column.set_max_width(380.0)?;
        column.children()?.add(title.clone())?;
        column.children()?.add(detail.clone())?;
        column.children()?.add(reload)?;

        let (root, theme_scope) = card(&column, Thickness::uniform(20.0))?;
        root.set_horizontal_alignment(HorizontalAlignment::Center)?;
        root.set_vertical_alignment(VerticalAlignment::Center)?;
        Ok(Self {
            root,
            theme_scope,
            title,
            detail,
        })
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let (ink, muted, _, _, _, _) = theme_palette(theme);
        self.title.set_foreground(Some(Paint::from(ink)))?;
        self.detail.set_foreground(Some(Paint::from(muted)))?;
        apply_card_theme(&self.root, &self.theme_scope, theme)
    }

    pub fn show(&self, visible: bool) -> rustolonia::Result<()> {
        self.root.set_visible(visible)
    }
}

#[cfg(test)]
mod tests {
    use now_browser_pdu::{NowBrowserHistoryEntry, NowBrowserOrigin};

    use super::*;

    fn download(id: u32, state: NowBrowserDownloadState, received: u64, total: u64) -> NowBrowserDownloadStateMsg {
        let mut download = NowBrowserDownloadStateMsg::new(
            id,
            format!("file-{id}.zip"),
            NowBrowserOrigin::new(NowBrowserOrigin::OPAQUE, ""),
        );
        download.state = state;
        download.received = received;
        download.total = total;
        download
    }

    // oracle: NOW_BROWSER_DOWNLOAD_STATE_MSG: total is all ones when the size is unknown; running and waiting
    // downloads take NOW_BROWSER_DOWNLOAD_ACTION_CANCEL and finished ones NOW_BROWSER_DOWNLOAD_ACTION_REMOVE
    // mutant: an unknown size shown as a huge one, a finished download offered a cancel, a running one removed, or a
    // waiting one offered a pause
    #[test]
    fn downloads_show_their_progress_and_what_their_button_does() {
        let unknown = NowBrowserDownloadStateMsg::UNKNOWN_TOTAL;
        assert_eq!(
            row(&download(
                1,
                NowBrowserDownloadState::IN_PROGRESS,
                512 * 1024,
                2 * 1024 * 1024
            )),
            Row {
                status: "512.0 KB of 2.0 MB".to_owned(),
                progress: Some(0.25),
                action: Some(Act::Cancel),
                pause: Some(Act::Pause),
            }
        );
        assert_eq!(
            row(&download(2, NowBrowserDownloadState::IN_PROGRESS, 100, unknown)),
            Row {
                status: "100 B".to_owned(),
                progress: None,
                action: Some(Act::Cancel),
                pause: Some(Act::Pause),
            }
        );
        assert_eq!(
            row(&download(3, NowBrowserDownloadState::WAITING, 0, unknown)).action,
            Some(Act::Cancel)
        );
        assert_eq!(
            row(&download(4, NowBrowserDownloadState::COMPLETE, 2048, 2048)),
            Row {
                status: "Done, 2.0 KB".to_owned(),
                progress: None,
                action: Some(Act::Remove),
                pause: None,
            }
        );
        assert_eq!(
            row(&download(5, NowBrowserDownloadState::CANCELLED, 0, unknown)).action,
            Some(Act::Remove)
        );
        // PAUSE applies to a running download, RESUME to a paused one, and a paused one still cancels.
        assert_eq!(
            row(&download(6, NowBrowserDownloadState::PAUSED, 1024, 4096)),
            Row {
                status: "Paused, 1.0 KB of 4.0 KB".to_owned(),
                progress: None,
                action: Some(Act::Cancel),
                pause: Some(Act::Resume),
            }
        );
        assert_eq!(
            row(&download(7, NowBrowserDownloadState::WAITING, 0, unknown)).pause,
            None
        );
        assert_eq!(Act::Resume.action(), NowBrowserDownloadAction::RESUME);
        assert_eq!(
            fullscreen_hint("a.test"),
            "a.test is now full screen. Press Esc to exit"
        );
    }

    // oracle: NOW_BROWSER_DOWNLOAD_REMOVED_MSG takes a download off the list; the panel lists the newest first
    // mutant: a state update reordering the list, or a removed download kept
    #[test]
    fn the_list_keeps_arrival_order_and_takes_removals() {
        let mut downloads = Downloads::default();
        downloads.update(download(1, NowBrowserDownloadState::COMPLETE, 1, 1));
        downloads.update(download(2, NowBrowserDownloadState::IN_PROGRESS, 1, 2));
        downloads.update(download(1, NowBrowserDownloadState::COMPLETE, 1, 1));
        let ids = |downloads: &Downloads| downloads.newest().map(|d| d.download_id).collect::<Vec<_>>();
        assert_eq!(ids(&downloads), [2, 1]);
        assert_eq!(downloads.ended(), [1]);
        downloads.remove(1);
        assert_eq!(ids(&downloads), [2]);
        assert!(downloads.ended().is_empty());
    }

    // oracle: NOW_BROWSER_TAB_HISTORY_RSP_MSG: entries are oldest first with currentIndex naming the current one;
    // NOW_BROWSER_TAB_COMMAND_GO_TO_HISTORY_ENTRY takes the signed offset from it
    // mutant: the current entry listed, the back menu listed oldest first, or offsets counted from the wrong end
    #[test]
    fn history_menus_list_the_nearest_entries_first() {
        let entry = |title: &str, url: &str| NowBrowserHistoryEntry::new(0, title, url);
        let response = NowBrowserTabHistoryRspMsg::new(
            1,
            2,
            vec![
                entry("One", "https://one.test/"),
                entry("", "https://two.test/"),
                entry("Three", "https://three.test/"),
                entry("Four", "https://four.test/"),
            ],
        )
        .unwrap();
        assert_eq!(
            history_entries(&response, HistoryButton::Back),
            [("https://two.test/".to_owned(), -1), ("One".to_owned(), -2)]
        );
        assert_eq!(
            history_entries(&response, HistoryButton::Forward),
            [("Four".to_owned(), 1)]
        );
        let with_blank = NowBrowserTabHistoryRspMsg::new(
            1,
            2,
            vec![
                entry("", "about:blank"),
                entry("Example", "https://example.com/"),
                entry("Current", "https://current.test/"),
                entry("", "about:blank"),
                entry("Next", "https://next.test/"),
            ],
        )
        .unwrap();
        assert_eq!(
            history_entries(&with_blank, HistoryButton::Back),
            [("Example".to_owned(), -1)],
            "about:blank should be omitted from back history"
        );
        assert_eq!(
            history_entries(&with_blank, HistoryButton::Forward),
            [("Next".to_owned(), 2)],
            "skipping about:blank should preserve the exact forward navigation offset"
        );
        assert_eq!(match_count(0, 0), "No results");
        assert_eq!(match_count(7, 3), "3/7");
        assert_eq!(match_count(7, 0), "7 matches", "nothing selected yet");
        assert_eq!(match_count(1, 0), "1 match");
    }

    #[test]
    fn safe_external_url_filters_dangerous_and_http_schemes() {
        assert!(is_safe_external_url("mailto:support@devolutions.net"));
        assert!(is_safe_external_url("rdm://open?id=42"));
        assert!(is_safe_external_url("vscode+insiders://file/foo"));
        assert!(!is_safe_external_url("https://example.com"));
        assert!(!is_safe_external_url("http://example.com"));
        assert!(!is_safe_external_url("javascript:alert(1)"));
        assert!(!is_safe_external_url("file:///etc/passwd"));
        assert!(!is_safe_external_url("ms-msdt:/id/PCWDiagnostic"));
        assert!(!is_safe_external_url("search-ms:query=foo"));
        assert!(!is_safe_external_url("ms-appinstaller:?source=evil"));
        assert!(!is_safe_external_url("mailto:a@b\r\nc"));
        assert!(!is_safe_external_url("123bad:foo"));
        assert!(!is_safe_external_url("mailto:"));
        assert!(is_safe_handoff_url(
            NowBrowserExternalKind::CLIENT_BROWSER,
            "https://devolutions.net/docs"
        ));
        assert!(is_safe_handoff_url(
            NowBrowserExternalKind::CLIENT_BROWSER,
            "http://example.com"
        ));
        assert!(!is_safe_handoff_url(
            NowBrowserExternalKind::CLIENT_BROWSER,
            "file:///etc/passwd"
        ));
        assert!(!is_safe_handoff_url(
            NowBrowserExternalKind::CLIENT_BROWSER,
            "mailto:a@b.com"
        ));
    }

    #[test]
    fn indicator_summary_formats_active_resources() {
        assert_eq!(indicator_summary(NowBrowserIndicators::empty(), "meet.test"), None);
        assert_eq!(
            indicator_summary(
                NowBrowserIndicators::CAMERA | NowBrowserIndicators::MICROPHONE,
                "meet.test",
            ),
            Some("Camera \u{00B7} Microphone active \u{2014} meet.test".to_owned())
        );
        assert_eq!(
            indicator_summary(NowBrowserIndicators::LOCATION, ""),
            Some("Location active".to_owned())
        );
    }

    #[test]
    fn context_menu_level_items_filters_by_parent_submenu() {
        let items = vec![
            NowBrowserPopupItem {
                item_id: 1,
                parent_id: 0,
                item_type: NowBrowserPopupItemType::COMMAND,
                flags: NowBrowserPopupItemFlags::ENABLED,
                icon: 0,
                label: "Back".to_owned(),
                sublabel: String::new(),
                accelerator: String::new(),
            },
            NowBrowserPopupItem {
                item_id: 2,
                parent_id: 0,
                item_type: NowBrowserPopupItemType::SUBMENU,
                flags: NowBrowserPopupItemFlags::ENABLED,
                icon: 0,
                label: "More tools".to_owned(),
                sublabel: String::new(),
                accelerator: String::new(),
            },
            NowBrowserPopupItem {
                item_id: 3,
                parent_id: 2,
                item_type: NowBrowserPopupItemType::COMMAND,
                flags: NowBrowserPopupItemFlags::ENABLED,
                icon: 0,
                label: "Inspect".to_owned(),
                sublabel: String::new(),
                accelerator: String::new(),
            },
        ];
        let root_ids: Vec<u32> = menu_level_items(&items, 0).iter().map(|i| i.item_id).collect();
        let sub_ids: Vec<u32> = menu_level_items(&items, 2).iter().map(|i| i.item_id).collect();
        assert_eq!(root_ids, [1, 2]);
        assert_eq!(sub_ids, [3]);
    }
}
