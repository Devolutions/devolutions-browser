//! What the window shows over the page besides the questions pages ask: the active tab's status text, the find bar,
//! the downloads and the menus of the back and forward buttons. The server hands each over NOW-BROWSER when the window
//! asks for it.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

use devolutions_browser_chrome::{HistoryButton, Theme};
use now_browser_pdu::{
    NowBrowserDownloadAction, NowBrowserDownloadState, NowBrowserDownloadStateMsg, NowBrowserTabHistoryRspMsg,
};
use rustolonia::{
    AppScope, AsControl, Border, Button, Color, CornerRadius, FontWeight, HorizontalAlignment, Key, KeyModifiers,
    MenuFlyout, MenuItem, NavigationMethod, Orientation, Paint, PlacementMode, ProgressBar, ScrollViewer, StackPanel,
    TextBlock, TextBox, TextWrapping, ThemeVariantScope, Thickness, VerticalAlignment,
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

fn downloaded_file_path(file_name: &str) -> Option<PathBuf> {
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
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", ""])
        .arg(&path)
        .spawn();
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
        HistoryButton::Forward => (current + 1..entries.len())
            .filter(is_visible_entry)
            .take(HISTORY_ENTRIES)
            .map(label)
            .collect(),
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
}
