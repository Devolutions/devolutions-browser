//! Native desktop browser overlays drawn over the remote page with Rustolonia:
//!
//! - Bookmarks bar docked directly below the toolbar (`Ctrl+Shift+B`)
//! - Omnibox autocomplete dropdown positioned below the address bar while typing
//! - Built-in New Tab Page (`NewTabView`) shown on blank tabs
//! - Anchored Bookmark editor popover (`Ctrl+D` / toolbar star)
//! - Lightweight hover tooltip pill for toolbar controls and tabs
//! - Main browser menu (`⋮`) flyout
//! - Full-width page panels (Settings `Ctrl+,`, Bookmarks manager `Ctrl+Shift+O`, History `Ctrl+H`)
//!   and compact dialogs (Profiles switcher/manager, Clear Browsing Data `Ctrl+Shift+Del`).

use std::cell::{Cell, RefCell};
use std::path::{Path as FsPath, PathBuf};
use std::rc::Rc;

use devolutions_browser_chrome::Theme;
use rustolonia::{
    AppScope, AsControl, Border, Button, Canvas, CheckBox, Color, ComboBox, ComboBoxItem, CornerRadius, FontWeight,
    GradientStop, Grid, HorizontalAlignment, Image, Key, KeyModifiers, MenuFlyout, MenuItem, Orientation, Paint, Panel,
    Path, PenLineCap, PenLineJoin, PlacementMode, RadialGradientBrush, RelativePoint, RelativeScalar, RelativeUnit,
    ScrollViewer, StackPanel, Stretch, Style, StyleSheet, TextBlock, TextBox, TextWrapping, ThemeVariantScope,
    Thickness, VerticalAlignment, Viewbox,
};

use crate::omnibox::Suggestion;
use crate::settings::{SearchEngine, Settings, StartupBehavior, ThemeMode, parse_origin_list};
use crate::storage::{
    Bookmark, ClearDataOptions, ClearScope, HistoryEntry, SitePermissionDecision, SitePrefsStore,
    permission_display_label,
};

/// Height of the bookmarks bar in device-independent pixels when visible.
pub const BOOKMARKS_BAR_HEIGHT: f64 = 30.0;

const BOOKMARKS_BAR_SLOTS: usize = 12;
const OMNIBOX_SLOTS: usize = 8;
const LIST_SLOTS: usize = 60;
const PROFILE_SLOTS: usize = 20;
const FOLDER_CHIP_SLOTS: usize = 7;
const SITE_PREF_SLOTS: usize = 24;

/// Official Devolutions Browser vector mark and wordmark geometry (from `assets/logo.svg` & `assets/logo-dark.svg`).
const BRAND_EMBLEM_STROKE: &str = "M53 128A57 57 0 1 1 115 151L70 106L105 71L126 92L110 108";
const BRAND_EMBLEM_DOTS: &str = "M64 138H78V152H64Z M48 156H59V167H48Z";
const BRAND_WORDMARK_DEVOLUTIONS: &str = "M270.322,66.046Q270.322,76.975 264.101,82.787Q257.880,88.600 246.134,88.600L233.600,88.600L233.600,44.340L247.496,44.340Q258.334,44.340 264.328,50.062Q270.322,55.784 270.322,66.046ZM260.574,66.288Q260.574,52.030 247.980,52.030L242.985,52.030L242.985,80.850L247.011,80.850Q260.574,80.850 260.574,66.288ZM292.785,60.688Q289.848,60.688 288.183,62.550Q286.518,64.412 286.276,67.832L299.233,67.832Q299.173,64.412 297.447,62.550Q295.721,60.688 292.785,60.688ZM294.087,89.205Q285.913,89.205 281.311,84.695Q276.710,80.184 276.710,71.919Q276.710,63.412 280.963,58.766Q285.217,54.119 292.724,54.119Q299.899,54.119 303.895,58.205Q307.891,62.292 307.891,69.497L307.891,73.978L286.064,73.978Q286.216,77.913 288.395,80.123Q290.575,82.333 294.510,82.333Q297.568,82.333 300.293,81.698Q303.017,81.062 305.984,79.669L305.984,86.814Q303.562,88.025 300.807,88.615Q298.052,89.205 294.087,89.205ZM323.452,88.600L310.555,54.754L320.213,54.754L326.752,74.038Q327.842,77.702 328.114,80.971L328.296,80.971Q328.447,78.065 329.658,74.038L336.167,54.754L345.824,54.754L332.927,88.600L323.452,88.600ZM358.024,71.617Q358.024,76.642 359.674,79.215Q361.324,81.788 365.048,81.788Q368.741,81.788 370.361,79.230Q371.980,76.672 371.980,71.617Q371.980,66.591 370.345,64.079Q368.711,61.566 364.987,61.566Q361.294,61.566 359.659,64.063Q358.024,66.561 358.024,71.617ZM381.426,71.617Q381.426,79.881 377.066,84.543Q372.707,89.205 364.926,89.205Q360.052,89.205 356.329,87.071Q352.605,84.937 350.607,80.941Q348.609,76.945 348.609,71.617Q348.609,63.322 352.938,58.720Q357.267,54.119 365.108,54.119Q369.982,54.119 373.706,56.238Q377.429,58.357 379.427,62.323Q381.426,66.288 381.426,71.617ZM398.288,88.600L389.054,88.600L389.054,41.495L398.288,41.495L398.288,88.600ZM431.952,88.600L430.711,84.271L430.226,84.271Q428.743,86.632 426.018,87.919Q423.294,89.205 419.812,89.205Q413.848,89.205 410.821,86.012Q407.794,82.818 407.794,76.824L407.794,54.754L417.027,54.754L417.027,74.523Q417.027,78.186 418.329,80.017Q419.631,81.849 422.476,81.849Q426.351,81.849 428.077,79.261Q429.802,76.672 429.802,70.678L429.802,54.754L439.036,54.754L439.036,88.600L431.952,88.600ZM462.982,81.849Q465.404,81.849 468.795,80.789L468.795,87.662Q465.343,89.205 460.318,89.205Q454.778,89.205 452.250,86.405Q449.722,83.605 449.722,78.004L449.722,61.687L445.302,61.687L445.302,57.782L450.388,54.694L453.052,47.549L458.956,47.549L458.956,54.754L468.431,54.754L468.431,61.687L458.956,61.687L458.956,78.004Q458.956,79.972 460.061,80.911Q461.166,81.849 462.982,81.849ZM475.243,46.005Q475.243,41.495 480.268,41.495Q485.294,41.495 485.294,46.005Q485.294,48.155 484.037,49.350Q482.781,50.546 480.268,50.546Q475.243,50.546 475.243,46.005ZM484.870,88.600L475.636,88.600L475.636,54.754L484.870,54.754L484.870,88.600ZM501.914,71.617Q501.914,76.642 503.564,79.215Q505.214,81.788 508.937,81.788Q512.631,81.788 514.250,79.230Q515.870,76.672 515.870,71.617Q515.870,66.591 514.235,64.079Q512.600,61.566 508.877,61.566Q505.183,61.566 503.549,64.063Q501.914,66.561 501.914,71.617ZM525.315,71.617Q525.315,79.881 520.956,84.543Q516.596,89.205 508.816,89.205Q503.942,89.205 500.218,87.071Q496.495,84.937 494.497,80.941Q492.499,76.945 492.499,71.617Q492.499,63.322 496.828,58.720Q501.157,54.119 508.998,54.119Q513.872,54.119 517.595,56.238Q521.319,58.357 523.317,62.323Q525.315,66.288 525.315,71.617ZM564.186,88.600L554.953,88.600L554.953,68.831Q554.953,65.168 553.651,63.337Q552.349,61.505 549.504,61.505Q545.629,61.505 543.903,64.094Q542.177,66.682 542.177,72.676L542.177,88.600L532.944,88.600L532.944,54.754L539.998,54.754L541.239,59.083L541.754,59.083Q543.298,56.631 546.007,55.375Q548.717,54.119 552.168,54.119Q558.071,54.119 561.129,57.312Q564.186,60.506 564.186,66.531L564.186,88.600ZM597.305,78.549Q597.305,83.756 593.688,86.481Q590.070,89.205 582.865,89.205Q579.172,89.205 576.568,88.706Q573.965,88.206 571.694,87.238L571.694,79.609Q574.267,80.820 577.491,81.637Q580.716,82.454 583.168,82.454Q588.193,82.454 588.193,79.548Q588.193,78.458 587.527,77.777Q586.861,77.096 585.226,76.233Q583.592,75.371 580.867,74.220Q576.962,72.585 575.130,71.193Q573.299,69.800 572.466,67.999Q571.634,66.198 571.634,63.564Q571.634,59.053 575.130,56.586Q578.627,54.119 585.045,54.119Q591.160,54.119 596.942,56.783L594.157,63.443Q591.614,62.353 589.404,61.657Q587.194,60.960 584.893,60.960Q580.806,60.960 580.806,63.170Q580.806,64.412 582.123,65.320Q583.440,66.228 587.890,68.014Q591.856,69.619 593.703,71.011Q595.550,72.404 596.427,74.220Q597.305,76.037 597.305,78.549Z";
const BRAND_WORDMARK_BROWSER: &str = "M233.600,109.040L246.103,109.040Q254.912,109.040 258.848,111.674Q262.784,114.308 262.784,119.999Q262.784,123.935 260.589,126.493Q258.394,129.051 254.186,129.808L254.186,130.111Q264.267,131.836 264.267,140.706Q264.267,146.640 260.256,149.970Q256.244,153.300 249.039,153.300L233.600,153.300L233.600,109.040ZM238.746,127.991L247.223,127.991Q252.672,127.991 255.064,126.281Q257.455,124.571 257.455,120.514Q257.455,116.790 254.791,115.140Q252.127,113.490 246.315,113.490L238.746,113.490L238.746,127.991ZM238.746,132.351L238.746,148.910L247.980,148.910Q253.338,148.910 256.048,146.837Q258.757,144.763 258.757,140.343Q258.757,136.226 255.987,134.288Q253.217,132.351 247.556,132.351L238.746,132.351ZM288.153,119.515Q290.363,119.515 292.119,119.878L291.422,124.540Q289.364,124.086 287.789,124.086Q283.763,124.086 280.902,127.356Q278.041,130.625 278.041,135.499L278.041,153.300L273.016,153.300L273.016,120.120L277.163,120.120L277.739,126.266L277.981,126.266Q279.827,123.027 282.431,121.271Q285.035,119.515 288.153,119.515ZM326.963,136.680Q326.963,144.793 322.876,149.349Q318.789,153.905 311.584,153.905Q307.134,153.905 303.683,151.817Q300.232,149.728 298.355,145.822Q296.478,141.917 296.478,136.680Q296.478,128.567 300.535,124.041Q304.591,119.515 311.796,119.515Q318.759,119.515 322.861,124.147Q326.963,128.779 326.963,136.680ZM301.685,136.680Q301.685,143.037 304.228,146.367Q306.771,149.697 311.705,149.697Q316.640,149.697 319.198,146.383Q321.756,143.068 321.756,136.680Q321.756,130.353 319.198,127.068Q316.640,123.783 311.645,123.783Q306.710,123.783 304.198,127.023Q301.685,130.262 301.685,136.680ZM362.868,153.300L356.783,133.834Q356.207,132.048 354.633,125.721L354.391,125.721Q353.180,131.019 352.272,133.895L346.005,153.300L340.193,153.300L331.141,120.120L336.409,120.120Q339.618,132.623 341.298,139.162Q342.978,145.701 343.220,147.972L343.462,147.972Q343.795,146.246 344.537,143.507Q345.279,140.767 345.824,139.162L351.909,120.120L357.358,120.120L363.291,139.162Q364.987,144.369 365.592,147.911L365.834,147.911Q365.955,146.821 366.485,144.551Q367.015,142.280 372.797,120.120L378.004,120.120L368.831,153.300L362.868,153.300ZM405.402,144.248Q405.402,148.880 401.951,151.393Q398.499,153.905 392.263,153.905Q385.663,153.905 381.970,151.817L381.970,147.154Q384.362,148.365 387.101,149.062Q389.841,149.758 392.384,149.758Q396.320,149.758 398.439,148.502Q400.558,147.245 400.558,144.672Q400.558,142.735 398.878,141.357Q397.198,139.980 392.324,138.103Q387.692,136.377 385.739,135.091Q383.786,133.804 382.833,132.169Q381.879,130.534 381.879,128.264Q381.879,124.207 385.179,121.861Q388.479,119.515 394.231,119.515Q399.589,119.515 404.705,121.695L402.919,125.781Q397.924,123.723 393.868,123.723Q390.295,123.723 388.479,124.843Q386.662,125.963 386.662,127.931Q386.662,129.263 387.344,130.201Q388.025,131.140 389.538,131.988Q391.052,132.835 395.351,134.440Q401.254,136.589 403.328,138.769Q405.402,140.948 405.402,144.248ZM427.592,153.905Q420.236,153.905 415.982,149.425Q411.729,144.945 411.729,136.983Q411.729,128.960 415.680,124.238Q419.630,119.515 426.290,119.515Q432.527,119.515 436.160,123.617Q439.792,127.719 439.792,134.440L439.792,137.618L416.936,137.618Q417.087,143.461 419.888,146.488Q422.688,149.516 427.774,149.516Q433.132,149.516 438.369,147.276L438.369,151.756Q435.705,152.906 433.329,153.406Q430.953,153.905 427.592,153.905ZM426.230,123.723Q422.234,123.723 419.857,126.326Q417.481,128.930 417.057,133.531L434.404,133.531Q434.404,128.779 432.285,126.251Q430.165,123.723 426.230,123.723ZM463.496,119.515Q465.706,119.515 467.462,119.878L466.766,124.540Q464.707,124.086 463.133,124.086Q459.107,124.086 456.246,127.356Q453.385,130.625 453.385,135.499L453.385,153.300L448.360,153.300L448.360,120.120L452.507,120.120L453.082,126.266L453.325,126.266Q455.171,123.027 457.775,121.271Q460.378,119.515 463.496,119.515Z";
const SEARCH_ICON_PATH: &str = "M11.2,11.2 L14.75,14.75 M6.75,1.5 A5.25,5.25 0 1 0 6.75,12 A5.25,5.25 0 1 0 6.75,1.5";
const ROCKET_PNG: &[u8] = include_bytes!("../assets/rocket.png");

/// Materializes an embedded brand image into `data_root` so Avalonia's `Image` control can load it by path.
fn materialize_asset(data_root: &FsPath, file_name: &str, bytes: &[u8]) -> Option<PathBuf> {
    let path = data_root.join(file_name);
    if std::fs::read(&path).ok().as_deref() == Some(bytes) {
        return Some(path);
    }
    match std::fs::create_dir_all(data_root).and_then(|()| std::fs::write(&path, bytes)) {
        Ok(()) => Some(path),
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "Failed to write brand asset");
            None
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ThemePalette {
    ink: Color,
    muted: Color,
    surface: Color,
    page_bg: Color,
    row_bg: Color,
    accent_bg: Color,
    border: Color,
    warning: Color,
    tip_bg: Color,
    tip_ink: Color,
    variant: &'static str,
}

fn palette(theme: Theme) -> ThemePalette {
    match theme {
        Theme::Light => ThemePalette {
            ink: Color::rgb(0x20, 0x21, 0x24),
            muted: Color::rgb(0x5F, 0x63, 0x68),
            surface: Color::rgb(0xFF, 0xFF, 0xFF),
            page_bg: Color::rgb(0xF8, 0xF9, 0xFA),
            row_bg: Color::rgb(0xFF, 0xFF, 0xFF),
            accent_bg: Color::rgb(0xE8, 0xF0, 0xFE),
            border: Color::rgb(0xDA, 0xDC, 0xE0),
            warning: Color::rgb(0xB0, 0x60, 0x00),
            tip_bg: Color::argb(0xEA, 0x20, 0x21, 0x24),
            tip_ink: Color::rgb(0xFF, 0xFF, 0xFF),
            variant: "Light",
        },
        Theme::Dark => ThemePalette {
            ink: Color::rgb(0xE8, 0xEA, 0xED),
            muted: Color::rgb(0x9A, 0xA0, 0xA6),
            surface: Color::rgb(0x29, 0x2A, 0x2D),
            page_bg: Color::rgb(0x20, 0x21, 0x24),
            row_bg: Color::rgb(0x29, 0x2A, 0x2D),
            accent_bg: Color::rgb(0x3C, 0x40, 0x43),
            border: Color::rgb(0x4A, 0x4C, 0x52),
            warning: Color::rgb(0xF6, 0xAD, 0x55),
            tip_bg: Color::argb(0xF2, 0x16, 0x17, 0x19),
            tip_ink: Color::rgb(0xF1, 0xF3, 0xF4),
            variant: "Dark",
        },
    }
}

const INK: Color = Color::rgb(0x20, 0x21, 0x24);
const MUTED: Color = Color::rgb(0x5F, 0x63, 0x68);
const ROW_BG: Color = Color::rgb(0xFF, 0xFF, 0xFF);
const BORDER_COLOR: Color = Color::rgb(0xDA, 0xDC, 0xE0);
const WARNING_INK: Color = Color::rgb(0xB0, 0x60, 0x00);

/// Which overlay panel is currently open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelKind {
    Settings,
    Profiles,
    Bookmarks,
    History,
    ClearData,
    BookmarkPopover,
}

/// Items in the main browser menu (`⋮`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuCommand {
    NewTab,
    NewWindow,
    NewGuestWindow,
    ZoomIn,
    ZoomReset,
    ZoomOut,
    BookmarksManager,
    ToggleBookmarksBar,
    History,
    Downloads,
    Print,
    Find,
    Fullscreen,
    ClearData,
    Profiles,
    Settings,
}

/// Events emitted by any overlay widget back to the window controller.
#[derive(Debug, Clone)]
pub enum OverlayEvent {
    OpenUrl { url: String, new_tab: bool },
    SubmitSearch(String),
    ClosePanel,
    SaveSettings(Settings),
    ToggleBookmarkCurrent,
    SaveBookmark { url: String, title: String, folder: String },
    RemoveBookmark(String),
    RemoveHistory(String),
    FilterBookmarks { query: String, folder: String },
    FilterHistory(String),
    OpenBookmarksManager,
    OpenClearData,
    ClearData(ClearDataOptions),
    OpenProfile(String),
    CreateProfile(String),
    RenameProfile { old: String, new: String },
    DeleteProfile(String),
    NewGuestWindow,
    MenuAction(MenuCommand),
    RevokeSitePermission { origin: String, permission: String },
    ResetSiteZoom(String),
    ClearAllSitePrefs,
}

/// Snapshot of a single profile shown in the Profiles panel.
#[derive(Debug, Clone)]
pub struct ProfileRowInfo {
    pub name: String,
    pub current: bool,
    pub running: bool,
}

fn themed_card(
    child: &impl AsControl,
    padding: Thickness,
    width: f64,
) -> rustolonia::Result<(Border, ThemeVariantScope)> {
    let scope = ThemeVariantScope::new()?;
    scope.set_requested_theme_variant("Light")?;
    scope.set_child(child)?;
    let root = Border::new()?;
    root.set_child(&scope)?;
    root.set_padding(padding)?;
    root.set_width(width)?;
    root.set_corner_radius(CornerRadius::uniform(10.0))?;
    root.set_background(Some(Paint::from(Color::rgb(0xFF, 0xFF, 0xFF))))?;
    root.set_border_brush(Some(Paint::from(Color::rgb(0xD0, 0xD0, 0xD0))))?;
    root.set_border_thickness(Thickness::uniform(1.0))?;
    root.set_box_shadow("0 8 24 0 #48000000")?;
    root.set_horizontal_alignment(HorizontalAlignment::Center)?;
    root.set_vertical_alignment(VerticalAlignment::Top)?;
    root.set_visible(false)?;
    Ok((root, scope))
}

fn themed_page(child: &impl AsControl) -> rustolonia::Result<(Border, ThemeVariantScope)> {
    let scope = ThemeVariantScope::new()?;
    scope.set_requested_theme_variant("Light")?;
    scope.set_child(child)?;
    let root = Border::new()?;
    root.set_child(&scope)?;
    root.set_background(Some(Paint::from(Color::rgb(0xF8, 0xF9, 0xFA))))?;
    root.set_horizontal_alignment(HorizontalAlignment::Stretch)?;
    root.set_vertical_alignment(VerticalAlignment::Stretch)?;
    root.set_visible(false)?;
    Ok((root, scope))
}

fn apply_card_theme(root: &Border, scope: &ThemeVariantScope, theme: Theme) -> rustolonia::Result<()> {
    let p = palette(theme);
    scope.set_requested_theme_variant(p.variant)?;
    root.set_background(Some(Paint::from(p.surface)))?;
    root.set_border_brush(Some(Paint::from(p.border)))
}

fn apply_page_theme(root: &Border, scope: &ThemeVariantScope, theme: Theme) -> rustolonia::Result<()> {
    let p = palette(theme);
    scope.set_requested_theme_variant(p.variant)?;
    root.set_background(Some(Paint::from(p.page_bg)))
}

fn label(size: f64, color: Color, text: &str) -> rustolonia::Result<TextBlock> {
    let block = TextBlock::new()?;
    block.set_font_size(size)?;
    block.set_foreground(Some(Paint::from(color)))?;
    block.set_text_trimming("CharacterEllipsis")?;
    block.set_text(text)?;
    Ok(block)
}

fn header_row(
    scope: &AppScope,
    title_text: &str,
    title_width: f64,
    on_close: Rc<dyn Fn(OverlayEvent)>,
) -> rustolonia::Result<(StackPanel, TextBlock)> {
    let title = label(18.0, INK, title_text)?;
    title.set_font_weight(FontWeight::DemiBold)?;
    title.set_vertical_alignment(VerticalAlignment::Center)?;
    title.set_width(title_width)?;
    let close = Button::new()?;
    close.set_content_text("\u{2715}")?;
    close.set_tool_tip_tip("Close (Esc)")?;
    close.set_min_width(32.0)?;
    close.on_click(scope, move |()| on_close(OverlayEvent::ClosePanel))?;
    let row = StackPanel::new()?;
    row.set_orientation(Orientation::Horizontal)?;
    row.set_spacing(8.0)?;
    row.children()?.add(title.clone())?;
    row.children()?.add(close)?;
    Ok((row, title))
}

fn field_group(caption: &str, control: &impl AsControl) -> rustolonia::Result<(StackPanel, TextBlock)> {
    let group = StackPanel::new()?;
    group.set_orientation(Orientation::Vertical)?;
    group.set_spacing(4.0)?;
    let lbl = label(12.0, MUTED, caption)?;
    group.children()?.add(lbl.clone())?;
    group.children()?.add(control)?;
    Ok((group, lbl))
}

/// Horizontal bookmarks bar docked directly beneath the toolbar.
pub struct BookmarksBar {
    root: Border,
    theme_scope: ThemeVariantScope,
    slots: Vec<(Button, Rc<RefCell<String>>)>,
    empty_hint: TextBlock,
    shown: bool,
}

impl BookmarksBar {
    pub fn new(scope: &AppScope, events: Rc<dyn Fn(OverlayEvent)>) -> rustolonia::Result<Self> {
        let row = StackPanel::new()?;
        row.set_orientation(Orientation::Horizontal)?;
        row.set_spacing(4.0)?;
        row.set_vertical_alignment(VerticalAlignment::Center)?;

        let mut slots = Vec::with_capacity(BOOKMARKS_BAR_SLOTS);
        for _ in 0..BOOKMARKS_BAR_SLOTS {
            let button = Button::new()?;
            button.set_height(22.0)?;
            button.set_padding(Thickness::new(8.0, 1.0, 8.0, 1.0))?;
            button.set_font_size(12.0)?;
            button.set_max_width(160.0)?;
            button.set_visible(false)?;
            let url = Rc::new(RefCell::new(String::new()));
            {
                let events = Rc::clone(&events);
                let url = Rc::clone(&url);
                button.on_click(scope, move |()| {
                    let target = url.borrow().clone();
                    if !target.is_empty() {
                        events(OverlayEvent::OpenUrl {
                            url: target,
                            new_tab: false,
                        });
                    }
                })?;
            }
            row.children()?.add(button.clone())?;
            slots.push((button, url));
        }

        let empty_hint = label(
            12.0,
            MUTED,
            "No bookmarks yet \u{2014} click \u{2606} or press Ctrl+D to bookmark a page",
        )?;
        empty_hint.set_vertical_alignment(VerticalAlignment::Center)?;
        empty_hint.set_margin(Thickness::new(4.0, 0.0, 8.0, 0.0))?;
        row.children()?.add(empty_hint.clone())?;

        let manage = Button::new()?;
        manage.set_content_text("All bookmarks\u{2026}")?;
        manage.set_height(22.0)?;
        manage.set_padding(Thickness::new(8.0, 1.0, 8.0, 1.0))?;
        manage.set_font_size(12.0)?;
        {
            let events = Rc::clone(&events);
            manage.on_click(scope, move |()| events(OverlayEvent::OpenBookmarksManager))?;
        }
        row.children()?.add(manage)?;

        let theme_scope = ThemeVariantScope::new()?;
        theme_scope.set_requested_theme_variant("Light")?;
        theme_scope.set_child(&row)?;

        let root = Border::new()?;
        root.set_child(&theme_scope)?;
        root.set_height(BOOKMARKS_BAR_HEIGHT)?;
        root.set_padding(Thickness::new(8.0, 2.0, 8.0, 2.0))?;
        root.set_background(Some(Paint::from(Color::rgb(0xFF, 0xFF, 0xFF))))?;
        root.set_border_brush(Some(Paint::from(BORDER_COLOR)))?;
        root.set_border_thickness(Thickness::new(0.0, 0.0, 0.0, 1.0))?;
        root.set_horizontal_alignment(HorizontalAlignment::Stretch)?;
        root.set_vertical_alignment(VerticalAlignment::Top)?;
        root.set_visible(false)?;

        Ok(Self {
            root,
            theme_scope,
            slots,
            empty_hint,
            shown: false,
        })
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let p = palette(theme);
        self.theme_scope.set_requested_theme_variant(p.variant)?;
        self.root.set_background(Some(Paint::from(p.surface)))?;
        self.root.set_border_brush(Some(Paint::from(p.border)))?;
        self.empty_hint.set_foreground(Some(Paint::from(p.muted)))
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    /// Updates visibility, top offset (toolbar height in DIPs), and displayed bookmarks.
    pub fn refresh(&mut self, visible: bool, top: f64, bookmarks: &[Bookmark]) -> rustolonia::Result<()> {
        self.shown = visible;
        self.root.set_margin(Thickness::new(0.0, top, 0.0, 0.0))?;
        for (index, (button, url_slot)) in self.slots.iter().enumerate() {
            match bookmarks.get(index) {
                Some(bookmark) => {
                    let caption = if bookmark.title.is_empty() {
                        bookmark.url.as_str()
                    } else {
                        bookmark.title.as_str()
                    };
                    button.set_content_text(caption)?;
                    button.set_tool_tip_tip(&bookmark.url)?;
                    *url_slot.borrow_mut() = bookmark.url.clone();
                    button.set_visible(true)?;
                }
                None => {
                    url_slot.borrow_mut().clear();
                    button.set_visible(false)?;
                }
            }
        }
        self.empty_hint.set_visible(bookmarks.is_empty())?;
        self.root.set_visible(visible)
    }
}

struct OmniboxRow {
    button: Button,
    title: TextBlock,
    url: TextBlock,
    target: Rc<RefCell<String>>,
}

/// Floating omnibox autocomplete dropdown beneath the address bar.
pub struct OmniboxPopup {
    root: Border,
    theme_scope: ThemeVariantScope,
    theme: Cell<Theme>,
    rows: Vec<OmniboxRow>,
    count: usize,
    selected: Option<usize>,
}

impl OmniboxPopup {
    pub fn new(scope: &AppScope, events: Rc<dyn Fn(OverlayEvent)>) -> rustolonia::Result<Self> {
        let column = StackPanel::new()?;
        column.set_orientation(Orientation::Vertical)?;
        column.set_spacing(2.0)?;

        let mut rows = Vec::with_capacity(OMNIBOX_SLOTS);
        for _ in 0..OMNIBOX_SLOTS {
            let title = label(13.0, INK, "")?;
            let url = label(11.0, MUTED, "")?;
            let info = StackPanel::new()?;
            info.set_orientation(Orientation::Vertical)?;
            info.set_spacing(1.0)?;
            info.set_width(540.0)?;
            info.children()?.add(title.clone())?;
            info.children()?.add(url.clone())?;

            let button = Button::new()?;
            button.set_content(&info)?;
            button.set_horizontal_alignment(HorizontalAlignment::Stretch)?;
            button.set_horizontal_content_alignment(HorizontalAlignment::Left)?;
            button.set_padding(Thickness::new(10.0, 5.0, 10.0, 5.0))?;
            button.set_background(Some(Paint::from(ROW_BG)))?;
            button.set_visible(false)?;

            let target = Rc::new(RefCell::new(String::new()));
            {
                let events = Rc::clone(&events);
                let target = Rc::clone(&target);
                button.on_click(scope, move |()| {
                    let picked = target.borrow().clone();
                    if !picked.is_empty() {
                        events(OverlayEvent::OpenUrl {
                            url: picked,
                            new_tab: false,
                        });
                    }
                })?;
            }
            column.children()?.add(button.clone())?;
            rows.push(OmniboxRow {
                button,
                title,
                url,
                target,
            });
        }

        let (root, theme_scope) = themed_card(&column, Thickness::uniform(6.0), 580.0)?;
        Ok(Self {
            root,
            theme_scope,
            theme: Cell::new(Theme::Light),
            rows,
            count: 0,
            selected: None,
        })
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        self.theme.set(theme);
        let p = palette(theme);
        for (index, row) in self.rows.iter().enumerate() {
            row.title.set_foreground(Some(Paint::from(p.ink)))?;
            row.url.set_foreground(Some(Paint::from(p.muted)))?;
            let bg = if self.selected == Some(index) {
                p.accent_bg
            } else {
                p.row_bg
            };
            row.button.set_background(Some(Paint::from(bg)))?;
        }
        apply_card_theme(&self.root, &self.theme_scope, theme)
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    pub fn has_selection(&self) -> bool {
        self.selected.is_some()
    }

    /// Shows `suggestions` below `top` DIPs, resetting keyboard highlight.
    pub fn show(&mut self, suggestions: &[Suggestion], top: f64) -> rustolonia::Result<()> {
        let p = palette(self.theme.get());
        self.count = suggestions.len().min(OMNIBOX_SLOTS);
        self.selected = None;
        self.root.set_margin(Thickness::new(0.0, top + 2.0, 0.0, 0.0))?;
        for (index, row) in self.rows.iter().enumerate() {
            match suggestions.get(index) {
                Some(item) => {
                    let badge = item.kind.badge();
                    row.title.set_text(format!("[{badge}]  {}", item.title))?;
                    row.url.set_text(&item.url)?;
                    *row.target.borrow_mut() = item.url.clone();
                    row.button.set_background(Some(Paint::from(p.row_bg)))?;
                    row.button.set_visible(true)?;
                }
                None => {
                    row.target.borrow_mut().clear();
                    row.button.set_visible(false)?;
                }
            }
        }
        self.root.set_visible(self.count > 0)
    }

    pub fn hide(&mut self) -> rustolonia::Result<()> {
        self.count = 0;
        self.selected = None;
        self.root.set_visible(false)
    }

    /// Moves the keyboard highlight up (`-1`) or down (`+1`), returning the newly selected URL (or `None` when
    /// returning to the user's original typed text).
    pub fn move_selection(&mut self, delta: i32) -> rustolonia::Result<Option<String>> {
        if self.count == 0 {
            return Ok(None);
        }
        let p = palette(self.theme.get());
        let next = match (self.selected, delta > 0) {
            (None, true) => Some(0),
            (None, false) => Some(self.count - 1),
            (Some(idx), true) if idx + 1 < self.count => Some(idx + 1),
            (Some(_), true) => None,
            (Some(0), false) => None,
            (Some(idx), false) => Some(idx - 1),
        };
        self.selected = next;
        for (index, row) in self.rows.iter().take(self.count).enumerate() {
            let bg = if self.selected == Some(index) {
                p.accent_bg
            } else {
                p.row_bg
            };
            row.button.set_background(Some(Paint::from(bg)))?;
        }
        Ok(self.selected_url())
    }

    /// Returns the URL of the currently highlighted suggestion, if any.
    pub fn selected_url(&self) -> Option<String> {
        let index = self.selected?;
        let row = self.rows.get(index)?;
        let url = row.target.borrow().clone();
        (!url.is_empty()).then_some(url)
    }
}

/// Built-in minimal Devolutions-branded New Tab Page shown over blank tabs when no custom URL is configured.
pub struct NewTabView {
    root: Border,
    theme_scope: ThemeVariantScope,
    emblem_tile: Border,
    emblem_stroke: Path,
    emblem_dots: Path,
    wordmark_devolutions: Path,
    wordmark_browser: Path,
    search_shell: Border,
    search_icon: Path,
    search: TextBox,
    rocket: Option<Image>,
    theme: Rc<Cell<Theme>>,
    search_focused: Rc<Cell<bool>>,
}

/// Applies the themed surface, border, and shadow for the New Tab search pill.
fn style_search_shell(shell: &Border, icon: &Path, theme: Theme, focused: bool) -> rustolonia::Result<()> {
    let (bg, border, border_w, shadow, icon_color) = match (theme, focused) {
        (Theme::Dark, false) => (
            Color::rgb(0x22, 0x25, 0x33),
            Color::rgb(0x35, 0x3B, 0x50),
            1.0,
            "0 8 24 0 #30000000",
            Color::rgb(0x8D, 0x94, 0xA6),
        ),
        (Theme::Dark, true) => (
            Color::rgb(0x27, 0x2B, 0x3C),
            Color::rgb(0x92, 0x7A, 0xFF),
            1.5,
            "0 8 28 0 #42000000",
            Color::rgb(0xB8, 0xA8, 0xFF),
        ),
        (Theme::Light, false) => (
            Color::rgb(0xFF, 0xFF, 0xFF),
            Color::rgb(0xD4, 0xD8, 0xE3),
            1.0,
            "0 6 20 0 #14000000",
            Color::rgb(0x6E, 0x73, 0x82),
        ),
        (Theme::Light, true) => (
            Color::rgb(0xFF, 0xFF, 0xFF),
            Color::rgb(0x5A, 0x45, 0xE0),
            1.5,
            "0 8 24 0 #1F5A45E0",
            Color::rgb(0x5A, 0x45, 0xE0),
        ),
    };
    shell.set_background(Some(Paint::from(bg)))?;
    shell.set_border_brush(Some(Paint::from(border)))?;
    shell.set_border_thickness(Thickness::uniform(border_w))?;
    shell.set_box_shadow(shadow)?;
    icon.set_stroke(Some(Paint::from(icon_color)))
}

impl NewTabView {
    pub fn new(scope: &AppScope, data_root: &FsPath, events: Rc<dyn Fn(OverlayEvent)>) -> rustolonia::Result<Self> {
        let emblem_stroke = Path::new()?;
        emblem_stroke.set_data(BRAND_EMBLEM_STROKE)?;
        emblem_stroke.set_stretch(Stretch::None)?;
        emblem_stroke.set_stroke_thickness(14.0)?;
        emblem_stroke.set_stroke_join(PenLineJoin::Miter)?;

        let emblem_dots = Path::new()?;
        emblem_dots.set_data(BRAND_EMBLEM_DOTS)?;
        emblem_dots.set_stretch(Stretch::None)?;

        let emblem_canvas = Canvas::new()?;
        emblem_canvas.set_width(200.0)?;
        emblem_canvas.set_height(200.0)?;
        emblem_canvas.children()?.add(emblem_stroke.clone())?;
        emblem_canvas.children()?.add(emblem_dots.clone())?;

        // Exact `translate(11 11) scale(0.89)` from `assets/logo.svg` & `assets/logo-dark.svg`.
        let emblem_view = Viewbox::new()?;
        emblem_view.set_stretch(Stretch::Uniform)?;
        emblem_view.set_width(178.0)?;
        emblem_view.set_height(178.0)?;
        emblem_view.set_child(&emblem_canvas)?;

        let emblem_tile = Border::new()?;
        emblem_tile.set_width(200.0)?;
        emblem_tile.set_height(200.0)?;
        emblem_tile.set_padding(Thickness::uniform(11.0))?;
        emblem_tile.set_corner_radius(CornerRadius::uniform(43.48))?;
        emblem_tile.set_border_thickness(Thickness::uniform(2.0))?;
        emblem_tile.set_box_shadow("0 14 34 0 #28000000")?;
        emblem_tile.set_child(&emblem_view)?;

        let wordmark_devolutions = Path::new()?;
        wordmark_devolutions.set_data(BRAND_WORDMARK_DEVOLUTIONS)?;
        wordmark_devolutions.set_stretch(Stretch::None)?;
        Canvas::set_top(&wordmark_devolutions, 4.0)?;

        let wordmark_browser = Path::new()?;
        wordmark_browser.set_data(BRAND_WORDMARK_BROWSER)?;
        wordmark_browser.set_stretch(Stretch::None)?;
        Canvas::set_top(&wordmark_browser, -9.0)?;

        let lockup_canvas = Canvas::new()?;
        lockup_canvas.set_width(603.0)?;
        lockup_canvas.set_height(200.0)?;
        lockup_canvas.children()?.add(emblem_tile.clone())?;
        lockup_canvas.children()?.add(wordmark_devolutions.clone())?;
        lockup_canvas.children()?.add(wordmark_browser.clone())?;

        let lockup = Viewbox::new()?;
        lockup.set_stretch(Stretch::Uniform)?;
        lockup.set_width(268.0)?;
        lockup.set_height(89.0)?;
        lockup.set_horizontal_alignment(HorizontalAlignment::Center)?;
        lockup.set_hit_test_visible(false)?;
        lockup.set_child(&lockup_canvas)?;

        let transparent = Paint::from(Color::rgba(0, 0, 0, 0));
        let search = TextBox::new()?;
        search.set_width(556.0)?;
        search.set_height(44.0)?;
        search.set_font_size(14.5)?;
        search.set_corner_radius(CornerRadius::uniform(22.0))?;
        search.set_background(Some(transparent.clone()))?;
        search.set_border_brush(Some(transparent.clone()))?;
        search.set_border_thickness(Thickness::uniform(0.0))?;
        search.set_padding(Thickness::new(44.0, 0.0, 18.0, 0.0))?;
        search.set_vertical_content_alignment(VerticalAlignment::Center)?;
        search.set_placeholder_text("Search Google")?;
        // Keep the inner TextBox transparent on hover/focus so `search_shell` owns the pill chrome.
        let search_styles = StyleSheet::new()
            .rule(
                Style::select("TextBox:pointerover")
                    .background(Some(transparent.clone()))
                    .border_brush(Some(transparent.clone()))
                    .border_thickness(Thickness::uniform(0.0)),
            )
            .rule(
                Style::select("TextBox:focus")
                    .background(Some(transparent.clone()))
                    .border_brush(Some(transparent.clone()))
                    .border_thickness(Thickness::uniform(0.0)),
            )
            .rule(
                Style::select("Border")
                    .background(Some(transparent.clone()))
                    .border_brush(Some(transparent))
                    .border_thickness(Thickness::uniform(0.0)),
            );
        scope.apply_control_styles(&search, search_styles)?;
        {
            let events = Rc::clone(&events);
            let field = search.clone();
            search.on_key_down(scope, move |key| {
                if key.key == Key::Return {
                    let query = field.text().ok().flatten().unwrap_or_default();
                    if !query.trim().is_empty() {
                        let _ = field.set_text("");
                        events(OverlayEvent::SubmitSearch(query));
                        key.handled = true;
                    }
                }
            })?;
        }

        let search_icon = Path::new()?;
        search_icon.set_data(SEARCH_ICON_PATH)?;
        search_icon.set_stretch(Stretch::Uniform)?;
        search_icon.set_width(15.0)?;
        search_icon.set_height(15.0)?;
        search_icon.set_stroke_thickness(1.6)?;
        search_icon.set_stroke_line_cap(PenLineCap::Round)?;
        search_icon.set_horizontal_alignment(HorizontalAlignment::Left)?;
        search_icon.set_vertical_alignment(VerticalAlignment::Center)?;
        search_icon.set_margin(Thickness::new(17.0, 0.0, 0.0, 0.0))?;
        search_icon.set_hit_test_visible(false)?;

        let search_grid = Grid::new()?;
        search_grid.set_width(556.0)?;
        search_grid.set_height(44.0)?;
        search_grid.children()?.add(search.clone())?;
        search_grid.children()?.add(search_icon.clone())?;

        let search_shell = Border::new()?;
        search_shell.set_width(560.0)?;
        search_shell.set_height(46.0)?;
        search_shell.set_corner_radius(CornerRadius::uniform(23.0))?;
        search_shell.set_horizontal_alignment(HorizontalAlignment::Center)?;
        search_shell.set_child(&search_grid)?;

        let theme = Rc::new(Cell::new(Theme::Light));
        let search_focused = Rc::new(Cell::new(false));
        {
            let shell = search_shell.clone();
            let icon = search_icon.clone();
            let theme = Rc::clone(&theme);
            let focused = Rc::clone(&search_focused);
            search.on_got_focus(scope, move |_| {
                focused.set(true);
                let _ = style_search_shell(&shell, &icon, theme.get(), true);
            })?;
        }
        {
            let shell = search_shell.clone();
            let icon = search_icon.clone();
            let theme = Rc::clone(&theme);
            let focused = Rc::clone(&search_focused);
            search.on_lost_focus(scope, move |()| {
                focused.set(false);
                let _ = style_search_shell(&shell, &icon, theme.get(), false);
            })?;
        }

        let center = StackPanel::new()?;
        center.set_orientation(Orientation::Vertical)?;
        center.set_spacing(30.0)?;
        center.set_horizontal_alignment(HorizontalAlignment::Center)?;
        center.set_vertical_alignment(VerticalAlignment::Center)?;
        center.set_margin(Thickness::new(24.0, 0.0, 24.0, 72.0))?;
        center.children()?.add(lockup)?;
        center.children()?.add(search_shell.clone())?;

        let page = Grid::new()?;
        page.set_horizontal_alignment(HorizontalAlignment::Stretch)?;
        page.set_vertical_alignment(VerticalAlignment::Stretch)?;
        page.children()?.add(center)?;

        let rocket = if let Some(rocket_path) = materialize_asset(data_root, "ntp-rocket.png", ROCKET_PNG) {
            let image = Image::new()?;
            image.set_source(rocket_path.to_string_lossy().as_ref())?;
            image.set_stretch(Stretch::Uniform)?;
            image.set_height(112.0)?;
            image.set_horizontal_alignment(HorizontalAlignment::Right)?;
            image.set_vertical_alignment(VerticalAlignment::Bottom)?;
            image.set_margin(Thickness::new(0.0, 0.0, 32.0, 20.0))?;
            image.set_hit_test_visible(false)?;
            page.children()?.add(image.clone())?;
            Some(image)
        } else {
            None
        };

        let (root, theme_scope) = themed_page(&page)?;
        let view = Self {
            root,
            theme_scope,
            emblem_tile,
            emblem_stroke,
            emblem_dots,
            wordmark_devolutions,
            wordmark_browser,
            search_shell,
            search_icon,
            search,
            rocket,
            theme,
            search_focused,
        };
        view.set_theme(Theme::Light)?;
        Ok(view)
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        self.theme.set(theme);
        let p = palette(theme);
        self.theme_scope.set_requested_theme_variant(p.variant)?;

        let (bg_stops, tile_bg, tile_border, emblem_color, devolutions_color, browser_color, rocket_opacity) =
            match theme {
                Theme::Dark => (
                    vec![
                        GradientStop::new(0.0, Color::rgb(0x23, 0x20, 0x36)),
                        GradientStop::new(0.55, Color::rgb(0x1B, 0x1C, 0x25)),
                        GradientStop::new(1.0, Color::rgb(0x18, 0x19, 0x20)),
                    ],
                    Color::rgb(0x21, 0x1B, 0x3C),
                    Color::rgb(0x38, 0x2F, 0x66),
                    Color::rgb(0x92, 0x7A, 0xFF),
                    Color::rgb(0xFF, 0xFF, 0xFF),
                    Color::rgb(0xC8, 0xCD, 0xD8),
                    0.38,
                ),
                Theme::Light => (
                    vec![
                        GradientStop::new(0.0, Color::rgb(0xF1, 0xEF, 0xFC)),
                        GradientStop::new(0.6, Color::rgb(0xF7, 0xF8, 0xFB)),
                        GradientStop::new(1.0, Color::rgb(0xF3, 0xF5, 0xF9)),
                    ],
                    Color::rgb(0xEE, 0xEC, 0xFC),
                    Color::rgb(0xDD, 0xD8, 0xFA),
                    Color::rgb(0x5A, 0x45, 0xE0),
                    Color::rgb(0x11, 0x13, 0x1A),
                    Color::rgb(0x4A, 0x4E, 0x59),
                    0.28,
                ),
            };

        let center = RelativePoint::new(0.5, 0.42, RelativeUnit::Relative);
        let radius = RelativeScalar::new(0.44, RelativeUnit::Relative);
        let bg = RadialGradientBrush::new(bg_stops, center, center, radius, radius);
        self.root.set_background(Some(Paint::RadialGradient(bg)))?;

        self.emblem_tile.set_background(Some(Paint::from(tile_bg)))?;
        self.emblem_tile.set_border_brush(Some(Paint::from(tile_border)))?;
        self.emblem_stroke.set_stroke(Some(Paint::from(emblem_color)))?;
        self.emblem_dots.set_fill(Some(Paint::from(emblem_color)))?;
        self.wordmark_devolutions
            .set_fill(Some(Paint::from(devolutions_color)))?;
        self.wordmark_browser.set_fill(Some(Paint::from(browser_color)))?;

        if let Some(rocket) = &self.rocket {
            rocket.set_opacity(rocket_opacity)?;
        }

        self.search.set_foreground(Some(Paint::from(p.ink)))?;
        style_search_shell(&self.search_shell, &self.search_icon, theme, self.search_focused.get())
    }

    pub fn refresh(&self, visible: bool, top: f64, engine_label: &str) -> rustolonia::Result<()> {
        self.root.set_margin(Thickness::new(0.0, top, 0.0, 0.0))?;
        if visible {
            self.search.set_placeholder_text(format!("Search {engine_label}"))?;
        }
        self.root.set_visible(visible)
    }
}

/// Anchored bookmark editor popover triggered by `Ctrl+D` or the address-bar star button.
pub struct BookmarkPopover {
    root: Border,
    theme_scope: ThemeVariantScope,
    heading: TextBlock,
    labels: Vec<TextBlock>,
    title_input: TextBox,
    folder_input: TextBox,
    url: Rc<RefCell<String>>,
}

impl BookmarkPopover {
    pub fn new(scope: &AppScope, events: Rc<dyn Fn(OverlayEvent)>) -> rustolonia::Result<Self> {
        let heading = label(15.0, INK, "Bookmark added")?;
        heading.set_font_weight(FontWeight::DemiBold)?;

        let url: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
        let title_input = TextBox::new()?;
        title_input.set_placeholder_text("Bookmark name")?;

        let folder_input = TextBox::new()?;
        folder_input.set_placeholder_text("Optional folder (e.g. Work, Dev)")?;

        let submit = {
            let events = Rc::clone(&events);
            let url = Rc::clone(&url);
            let title_input = title_input.clone();
            let folder_input = folder_input.clone();
            Rc::new(move || {
                let target = url.borrow().clone();
                if !target.is_empty() {
                    let title = title_input.text().ok().flatten().unwrap_or_default().trim().to_owned();
                    let folder = folder_input.text().ok().flatten().unwrap_or_default().trim().to_owned();
                    events(OverlayEvent::SaveBookmark {
                        url: target,
                        title,
                        folder,
                    });
                }
            })
        };

        for field in [&title_input, &folder_input] {
            let submit = Rc::clone(&submit);
            field.on_key_down(scope, move |key| {
                if key.key == Key::Return {
                    submit();
                    key.handled = true;
                }
            })?;
        }

        let remove = Button::new()?;
        remove.set_content_text("Remove")?;
        remove.set_min_width(82.0)?;
        {
            let events = Rc::clone(&events);
            let url = Rc::clone(&url);
            remove.on_click(scope, move |()| {
                let target = url.borrow().clone();
                if !target.is_empty() {
                    events(OverlayEvent::RemoveBookmark(target));
                }
                events(OverlayEvent::ClosePanel);
            })?;
        }

        let done = Button::new()?;
        done.set_content_text("Done")?;
        done.set_min_width(82.0)?;
        {
            let submit = Rc::clone(&submit);
            done.on_click(scope, move |()| submit())?;
        }

        let actions = StackPanel::new()?;
        actions.set_orientation(Orientation::Horizontal)?;
        actions.set_spacing(8.0)?;
        actions.set_horizontal_alignment(HorizontalAlignment::Right)?;
        actions.children()?.add(remove)?;
        actions.children()?.add(done)?;

        let (name_group, name_lbl) = field_group("Name", &title_input)?;
        let (folder_group, folder_lbl) = field_group("Folder", &folder_input)?;

        let column = StackPanel::new()?;
        column.set_orientation(Orientation::Vertical)?;
        column.set_spacing(10.0)?;
        column.children()?.add(heading.clone())?;
        column.children()?.add(name_group)?;
        column.children()?.add(folder_group)?;
        column.children()?.add(actions)?;

        let (root, theme_scope) = themed_card(&column, Thickness::uniform(14.0), 320.0)?;
        root.set_horizontal_alignment(HorizontalAlignment::Right)?;
        root.set_vertical_alignment(VerticalAlignment::Top)?;

        Ok(Self {
            root,
            theme_scope,
            heading,
            labels: vec![name_lbl, folder_lbl],
            title_input,
            folder_input,
            url,
        })
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let p = palette(theme);
        self.heading.set_foreground(Some(Paint::from(p.ink)))?;
        for lbl in &self.labels {
            lbl.set_foreground(Some(Paint::from(p.muted)))?;
        }
        apply_card_theme(&self.root, &self.theme_scope, theme)
    }

    pub fn open(&self, bookmark: &Bookmark, newly_added: bool, top: f64) -> rustolonia::Result<()> {
        self.root.set_margin(Thickness::new(16.0, top + 6.0, 24.0, 16.0))?;
        self.heading
            .set_text(if newly_added { "Bookmark added" } else { "Edit bookmark" })?;
        *self.url.borrow_mut() = bookmark.url.clone();
        self.title_input.set_text(&bookmark.title)?;
        self.folder_input.set_text(&bookmark.folder)?;
        self.root.set_visible(true)
    }

    pub fn close(&self) -> rustolonia::Result<()> {
        self.root.set_visible(false)
    }
}

/// Lightweight non-interactive hover tooltip pill for toolbar controls and tabs.
pub struct HoverTooltip {
    root: Border,
    text: TextBlock,
    shown_text: String,
}

impl HoverTooltip {
    pub fn new() -> rustolonia::Result<Self> {
        let text = label(12.0, Color::rgb(0xFF, 0xFF, 0xFF), "")?;
        let root = Border::new()?;
        root.set_child(&text)?;
        root.set_padding(Thickness::new(8.0, 4.0, 8.0, 4.0))?;
        root.set_corner_radius(CornerRadius::uniform(5.0))?;
        root.set_background(Some(Paint::from(Color::argb(0xEA, 0x20, 0x21, 0x24))))?;
        root.set_box_shadow("0 2 8 0 #40000000")?;
        root.set_max_width(420.0)?;
        root.set_horizontal_alignment(HorizontalAlignment::Left)?;
        root.set_vertical_alignment(VerticalAlignment::Top)?;
        root.set_hit_test_visible(false)?;
        root.set_visible(false)?;
        Ok(Self {
            root,
            text,
            shown_text: String::new(),
        })
    }

    pub fn root(&self) -> &Border {
        &self.root
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let p = palette(theme);
        self.root.set_background(Some(Paint::from(p.tip_bg)))?;
        self.text.set_foreground(Some(Paint::from(p.tip_ink)))
    }

    /// Shows `tip` near `(x_dip, y_dip)` clamped inside `window_width_dip`, or hides it for `None`.
    pub fn show(&mut self, tip: Option<&str>, x_dip: f64, y_dip: f64, window_width_dip: f64) -> rustolonia::Result<()> {
        let Some(tip) = tip.filter(|t| !t.is_empty()) else {
            if !self.shown_text.is_empty() {
                self.shown_text.clear();
                self.root.set_visible(false)?;
            }
            return Ok(());
        };
        if self.shown_text != tip {
            self.shown_text.clear();
            self.shown_text.push_str(tip);
            self.text.set_text(tip)?;
        }
        let left = (x_dip + 8.0).clamp(8.0, (window_width_dip - 260.0).max(8.0));
        let top = (y_dip + 18.0).max(8.0);
        self.root.set_margin(Thickness::new(left, top, 8.0, 8.0))?;
        self.root.set_visible(true)
    }

    pub fn hide(&mut self) -> rustolonia::Result<()> {
        self.show(None, 0.0, 0.0, 0.0)
    }
}

/// Main browser menu (`⋮`) flyout.
pub struct BrowserMenu {
    flyout: MenuFlyout,
    bookmarks_bar_item: MenuItem,
    zoom_reset_item: MenuItem,
}

impl BrowserMenu {
    pub fn new(scope: &AppScope, events: Rc<dyn Fn(OverlayEvent)>) -> rustolonia::Result<Self> {
        let flyout = MenuFlyout::new()?;
        flyout.set_placement(PlacementMode::Pointer)?;

        let add = |text: &str, cmd: MenuCommand| -> rustolonia::Result<MenuItem> {
            let item = MenuItem::new()?;
            item.set_header(text)?;
            let events = Rc::clone(&events);
            item.on_click(scope, move |()| events(OverlayEvent::MenuAction(cmd)))?;
            flyout.items()?.add(item.clone())?;
            Ok(item)
        };

        add("New tab\tCtrl+T", MenuCommand::NewTab)?;
        add("New window\tCtrl+N", MenuCommand::NewWindow)?;
        add("New guest window\tCtrl+Shift+N", MenuCommand::NewGuestWindow)?;
        add("Zoom in\tCtrl++", MenuCommand::ZoomIn)?;
        let zoom_reset_item = add("Reset zoom (100%)\tCtrl+0", MenuCommand::ZoomReset)?;
        add("Zoom out\tCtrl+-", MenuCommand::ZoomOut)?;
        add("Bookmarks\tCtrl+Shift+O", MenuCommand::BookmarksManager)?;
        let bookmarks_bar_item = add("Show bookmarks bar\tCtrl+Shift+B", MenuCommand::ToggleBookmarksBar)?;
        add("History\tCtrl+H", MenuCommand::History)?;
        add("Downloads\tCtrl+J", MenuCommand::Downloads)?;
        add("Print\u{2026}\tCtrl+P", MenuCommand::Print)?;
        add("Find in page\u{2026}\tCtrl+F", MenuCommand::Find)?;
        add("Fullscreen\tF11", MenuCommand::Fullscreen)?;
        add("Clear browsing data\u{2026}\tCtrl+Shift+Del", MenuCommand::ClearData)?;
        add("Profiles\u{2026}", MenuCommand::Profiles)?;
        add("Settings\tCtrl+,", MenuCommand::Settings)?;

        Ok(Self {
            flyout,
            bookmarks_bar_item,
            zoom_reset_item,
        })
    }

    pub fn open(
        &self,
        anchor: &impl AsControl,
        bookmarks_bar_shown: bool,
        zoom_percent: u32,
    ) -> rustolonia::Result<()> {
        let bar_label = if bookmarks_bar_shown {
            "\u{2713} Bookmarks bar\tCtrl+Shift+B"
        } else {
            "Show bookmarks bar\tCtrl+Shift+B"
        };
        self.bookmarks_bar_item.set_header(bar_label)?;
        self.zoom_reset_item
            .set_header(format!("Reset zoom ({zoom_percent}%)\tCtrl+0"))?;
        self.flyout.show_at_with_control(anchor)
    }
}

/// Whether the Settings panel is editing a local-server profile or a remote `--connect` profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsScope {
    LocalServer,
    RemoteServer,
}

/// Full-width Settings page (`Ctrl+,`) with immediate auto-save.
pub struct SettingsPanel {
    root: Border,
    theme_scope: ThemeVariantScope,
    title: TextBlock,
    labels: Vec<TextBlock>,
    local_server_groups: Vec<StackPanel>,
    hydrating: Rc<Cell<bool>>,
    theme_mode: ComboBox,
    startup: ComboBox,
    homepage: TextBox,
    new_tab_url: TextBox,
    search_engine: ComboBox,
    combo_items: Vec<ComboBoxItem>,
    combo_labels: Vec<TextBlock>,
    custom_search_url: TextBox,
    show_home: CheckBox,
    show_bookmarks_bar: CheckBox,
    proxy_server: TextBox,
    proxy_bypass: TextBox,
    allow_media: TextBox,
    allow_location: TextBox,
    idle_timeout: TextBox,
    status: TextBlock,
    site_prefs_header: TextBlock,
    site_prefs_empty: TextBlock,
    site_prefs_clear_all: Button,
    site_pref_slots: Vec<SitePrefSlot>,
}

#[derive(Clone)]
enum SitePrefAction {
    RevokePermission { origin: String, permission: String },
    ResetZoom(String),
}

struct SitePrefSlot {
    row: Border,
    origin: TextBlock,
    detail: TextBlock,
    remove: Button,
    action: Rc<RefCell<Option<SitePrefAction>>>,
}

struct HydrateGuard(Rc<Cell<bool>>);

impl HydrateGuard {
    fn enter(flag: &Rc<Cell<bool>>) -> Self {
        flag.set(true);
        Self(Rc::clone(flag))
    }
}

impl Drop for HydrateGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl SettingsPanel {
    pub fn new(scope: &AppScope, events: Rc<dyn Fn(OverlayEvent)>) -> rustolonia::Result<Self> {
        let hydrating = Rc::new(Cell::new(false));

        let mut combo_items = Vec::new();
        let mut combo_labels = Vec::new();
        let mut add_combo_item = |combo: &ComboBox, text: &str| -> rustolonia::Result<()> {
            let tb = TextBlock::new()?;
            tb.set_text(text)?;
            let item = ComboBoxItem::new()?;
            item.set_content(&tb)?;
            combo.items()?.add(item.clone())?;
            combo_items.push(item);
            combo_labels.push(tb);
            Ok(())
        };

        let theme_mode = ComboBox::new()?;
        theme_mode.set_width(420.0)?;
        for mode in ThemeMode::ALL {
            add_combo_item(&theme_mode, mode.label())?;
        }

        let startup = ComboBox::new()?;
        startup.set_width(420.0)?;
        for behavior in StartupBehavior::ALL {
            add_combo_item(&startup, behavior.label())?;
        }

        let homepage = TextBox::new()?;
        homepage.set_placeholder_text("https://www.google.com/")?;

        let new_tab_url = TextBox::new()?;
        new_tab_url.set_placeholder_text("Leave blank for built-in New Tab page")?;

        let search_engine = ComboBox::new()?;
        search_engine.set_width(420.0)?;
        for engine in SearchEngine::ALL {
            add_combo_item(&search_engine, engine.label())?;
        }

        let custom_search_url = TextBox::new()?;
        custom_search_url.set_placeholder_text("Custom search URL template with {query}")?;

        let show_home = CheckBox::new()?;
        show_home.set_content_text("Show Home button on toolbar")?;

        let show_bookmarks_bar = CheckBox::new()?;
        show_bookmarks_bar.set_content_text("Show Bookmarks bar (Ctrl+Shift+B)")?;

        let proxy_server = TextBox::new()?;
        proxy_server.set_placeholder_text("e.g. http://proxy.corp:8080 or socks5://127.0.0.1:1080")?;

        let proxy_bypass = TextBox::new()?;
        proxy_bypass.set_placeholder_text("e.g. localhost;127.0.0.1;*.internal")?;

        let allow_media = TextBox::new()?;
        allow_media.set_placeholder_text("Comma-separated origins or * (e.g. https://meet.example.com)")?;

        let allow_location = TextBox::new()?;
        allow_location.set_placeholder_text("Comma-separated origins or *")?;

        let idle_timeout = TextBox::new()?;
        idle_timeout.set_placeholder_text("120 (seconds, 10-86400)")?;

        let status = label(12.0, MUTED, "Changes are saved automatically.")?;

        let emit_save = {
            let hydrating = Rc::clone(&hydrating);
            let events = Rc::clone(&events);
            let theme_mode = theme_mode.clone();
            let startup = startup.clone();
            let homepage = homepage.clone();
            let new_tab_url = new_tab_url.clone();
            let search_engine = search_engine.clone();
            let custom_search_url = custom_search_url.clone();
            let show_home = show_home.clone();
            let show_bookmarks_bar = show_bookmarks_bar.clone();
            let proxy_server = proxy_server.clone();
            let proxy_bypass = proxy_bypass.clone();
            let allow_media = allow_media.clone();
            let allow_location = allow_location.clone();
            let idle_timeout = idle_timeout.clone();
            Rc::new(move || {
                if hydrating.get() {
                    return;
                }
                let theme_idx = usize::try_from(theme_mode.selected_index().unwrap_or(0)).unwrap_or(0);
                let startup_idx = usize::try_from(startup.selected_index().unwrap_or(0)).unwrap_or(0);
                let engine_idx = usize::try_from(search_engine.selected_index().unwrap_or(0)).unwrap_or(0);
                let hp = homepage.text().ok().flatten().unwrap_or_default();
                let timeout = idle_timeout
                    .text()
                    .ok()
                    .flatten()
                    .unwrap_or_default()
                    .trim()
                    .parse::<u64>()
                    .unwrap_or(Settings::default().idle_timeout_seconds)
                    .clamp(
                        crate::settings::MIN_IDLE_TIMEOUT_SECONDS,
                        crate::settings::MAX_IDLE_TIMEOUT_SECONDS,
                    );
                let next = Settings {
                    theme: ThemeMode::from_index(theme_idx),
                    homepage: if hp.trim().is_empty() {
                        Settings::default().homepage
                    } else {
                        hp.trim().to_owned()
                    },
                    new_tab_url: new_tab_url.text().ok().flatten().unwrap_or_default().trim().to_owned(),
                    search_engine: SearchEngine::from_index(engine_idx),
                    custom_search_url: custom_search_url
                        .text()
                        .ok()
                        .flatten()
                        .unwrap_or_default()
                        .trim()
                        .to_owned(),
                    startup: StartupBehavior::from_index(startup_idx),
                    show_home_button: show_home.is_checked().ok().flatten().unwrap_or(false),
                    show_bookmarks_bar: show_bookmarks_bar.is_checked().ok().flatten().unwrap_or(false),
                    proxy_server: proxy_server.text().ok().flatten().unwrap_or_default().trim().to_owned(),
                    proxy_bypass_list: proxy_bypass.text().ok().flatten().unwrap_or_default().trim().to_owned(),
                    allow_media: parse_origin_list(&allow_media.text().ok().flatten().unwrap_or_default()),
                    allow_location: parse_origin_list(&allow_location.text().ok().flatten().unwrap_or_default()),
                    idle_timeout_seconds: timeout,
                };
                events(OverlayEvent::SaveSettings(next));
            })
        };

        for combo in [&theme_mode, &startup, &search_engine] {
            let emit = Rc::clone(&emit_save);
            combo.on_selection_changed(scope, move |_args| emit())?;
        }
        for check in [&show_home, &show_bookmarks_bar] {
            let emit = Rc::clone(&emit_save);
            check.on_is_checked_changed(scope, move |()| emit())?;
        }
        for field in [
            &homepage,
            &new_tab_url,
            &custom_search_url,
            &proxy_server,
            &proxy_bypass,
            &allow_media,
            &allow_location,
            &idle_timeout,
        ] {
            let emit = Rc::clone(&emit_save);
            field.on_text_changed(scope, move |()| emit())?;
        }

        let mut labels = Vec::new();
        let form = StackPanel::new()?;
        form.set_orientation(Orientation::Vertical)?;
        form.set_spacing(12.0)?;

        let groups: Vec<(&str, rustolonia::Result<(StackPanel, TextBlock)>)> = vec![
            ("Theme", field_group("Appearance / Theme", &theme_mode)),
            ("Startup", field_group("On startup", &startup)),
            ("Homepage", field_group("Homepage URL", &homepage)),
            ("NewTab", field_group("New tab URL (optional)", &new_tab_url)),
            ("Search", field_group("Default search engine", &search_engine)),
            (
                "CustomSearch",
                field_group("Custom search URL (when Custom is selected)", &custom_search_url),
            ),
        ];
        for (_, res) in groups {
            let (group, lbl) = res?;
            labels.push(lbl);
            form.children()?.add(group)?;
        }
        form.children()?.add(show_home.clone())?;
        form.children()?.add(show_bookmarks_bar.clone())?;

        let mut local_server_groups = Vec::with_capacity(5);
        for res in [
            field_group("Proxy server (applies on next profile start)", &proxy_server),
            field_group("Proxy bypass list", &proxy_bypass),
            field_group(
                "Allowed camera & microphone origins (applies on next start)",
                &allow_media,
            ),
            field_group("Allowed location origins (applies on next start)", &allow_location),
            field_group("Background server idle timeout (seconds)", &idle_timeout),
        ] {
            let (group, lbl) = res?;
            labels.push(lbl);
            local_server_groups.push(group.clone());
            form.children()?.add(group)?;
        }

        let site_prefs_header = label(14.0, INK, "Saved site permissions & zoom")?;
        site_prefs_header.set_font_weight(FontWeight::DemiBold)?;
        site_prefs_header.set_vertical_alignment(VerticalAlignment::Center)?;

        let site_prefs_clear_all = Button::new()?;
        site_prefs_clear_all.set_content_text("Clear all")?;
        site_prefs_clear_all.set_visible(false)?;
        {
            let events = Rc::clone(&events);
            site_prefs_clear_all.on_click(scope, move |()| events(OverlayEvent::ClearAllSitePrefs))?;
        }

        let site_prefs_top = StackPanel::new()?;
        site_prefs_top.set_orientation(Orientation::Horizontal)?;
        site_prefs_top.set_spacing(12.0)?;
        site_prefs_top.children()?.add(site_prefs_header.clone())?;
        site_prefs_top.children()?.add(site_prefs_clear_all.clone())?;

        let site_prefs_empty = label(12.0, MUTED, "No saved site permissions or custom zoom levels.")?;

        let site_prefs_list = StackPanel::new()?;
        site_prefs_list.set_orientation(Orientation::Vertical)?;
        site_prefs_list.set_spacing(6.0)?;
        let mut site_pref_slots = Vec::with_capacity(SITE_PREF_SLOTS);
        for _ in 0..SITE_PREF_SLOTS {
            let origin = label(12.0, INK, "")?;
            origin.set_font_weight(FontWeight::Medium)?;
            origin.set_width(300.0)?;
            origin.set_vertical_alignment(VerticalAlignment::Center)?;

            let detail = label(12.0, MUTED, "")?;
            detail.set_width(220.0)?;
            detail.set_vertical_alignment(VerticalAlignment::Center)?;

            let action: Rc<RefCell<Option<SitePrefAction>>> = Rc::new(RefCell::new(None));
            let remove = Button::new()?;
            remove.set_content_text("Remove")?;
            {
                let events = Rc::clone(&events);
                let action = Rc::clone(&action);
                remove.on_click(scope, move |()| {
                    if let Some(target) = action.borrow().clone() {
                        match target {
                            SitePrefAction::RevokePermission { origin, permission } => {
                                events(OverlayEvent::RevokeSitePermission { origin, permission });
                            }
                            SitePrefAction::ResetZoom(origin) => {
                                events(OverlayEvent::ResetSiteZoom(origin));
                            }
                        }
                    }
                })?;
            }

            let inner = StackPanel::new()?;
            inner.set_orientation(Orientation::Horizontal)?;
            inner.set_spacing(10.0)?;
            inner.children()?.add(origin.clone())?;
            inner.children()?.add(detail.clone())?;
            inner.children()?.add(remove.clone())?;

            let row = Border::new()?;
            row.set_padding(Thickness::new(10.0, 6.0, 10.0, 6.0))?;
            row.set_corner_radius(CornerRadius::uniform(6.0))?;
            row.set_border_thickness(Thickness::uniform(1.0))?;
            row.set_border_brush(Some(Paint::from(BORDER_COLOR)))?;
            row.set_background(Some(Paint::from(ROW_BG)))?;
            row.set_child(&inner)?;
            row.set_visible(false)?;

            site_prefs_list.children()?.add(row.clone())?;
            site_pref_slots.push(SitePrefSlot {
                row,
                origin,
                detail,
                remove,
                action,
            });
        }

        let (header, title) = header_row(scope, "Settings", 640.0, events)?;

        let container = StackPanel::new()?;
        container.set_orientation(Orientation::Vertical)?;
        container.set_spacing(16.0)?;
        container.set_width(700.0)?;
        container.set_horizontal_alignment(HorizontalAlignment::Center)?;
        container.set_margin(Thickness::new(24.0, 24.0, 24.0, 32.0))?;
        container.children()?.add(header)?;
        container.children()?.add(status.clone())?;
        container.children()?.add(form)?;
        container.children()?.add(site_prefs_top)?;
        container.children()?.add(site_prefs_empty.clone())?;
        container.children()?.add(site_prefs_list)?;

        let scroll = ScrollViewer::new()?;
        scroll.set_content(&container)?;

        let (root, theme_scope) = themed_page(&scroll)?;
        Ok(Self {
            root,
            theme_scope,
            title,
            labels,
            local_server_groups,
            hydrating,
            theme_mode,
            startup,
            homepage,
            new_tab_url,
            search_engine,
            combo_items,
            combo_labels,
            custom_search_url,
            show_home,
            show_bookmarks_bar,
            proxy_server,
            proxy_bypass,
            allow_media,
            allow_location,
            idle_timeout,
            status,
            site_prefs_header,
            site_prefs_empty,
            site_prefs_clear_all,
            site_pref_slots,
        })
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        apply_page_theme(&self.root, &self.theme_scope, theme)?;
        let p = palette(theme);
        self.title.set_foreground(Some(Paint::from(p.ink)))?;
        self.status.set_foreground(Some(Paint::from(p.muted)))?;
        for lbl in &self.labels {
            lbl.set_foreground(Some(Paint::from(p.muted)))?;
        }
        for item in &self.combo_items {
            item.set_foreground(Some(Paint::from(p.ink)))?;
        }
        for tb in &self.combo_labels {
            tb.set_foreground(Some(Paint::from(p.ink)))?;
        }
        // Re-select each ComboBox while hydrating so Avalonia refreshes its cached
        // `SelectionBoxItem` `VisualBrush` for unfocused boxes after a runtime theme switch.
        let prev_hydrating = self.hydrating.replace(true);
        for combo in [&self.theme_mode, &self.startup, &self.search_engine] {
            combo.set_foreground(Some(Paint::from(p.ink)))?;
            let count = i32::try_from(combo.items()?.len()?).unwrap_or(0);
            let idx = combo.selected_index()?;
            if count > 1 && (0..count).contains(&idx) {
                let _ = combo.set_selected_index((idx + 1) % count);
                let _ = combo.set_selected_index(idx);
            }
        }
        self.hydrating.set(prev_hydrating);
        for check in [&self.show_home, &self.show_bookmarks_bar] {
            check.set_foreground(Some(Paint::from(p.ink)))?;
        }
        for field in [
            &self.homepage,
            &self.new_tab_url,
            &self.custom_search_url,
            &self.proxy_server,
            &self.proxy_bypass,
            &self.allow_media,
            &self.allow_location,
            &self.idle_timeout,
        ] {
            field.set_foreground(Some(Paint::from(p.ink)))?;
        }
        self.site_prefs_header.set_foreground(Some(Paint::from(p.ink)))?;
        self.site_prefs_empty.set_foreground(Some(Paint::from(p.muted)))?;
        for slot in &self.site_pref_slots {
            slot.row.set_background(Some(Paint::from(p.row_bg)))?;
            slot.row.set_border_brush(Some(Paint::from(p.border)))?;
            slot.origin.set_foreground(Some(Paint::from(p.ink)))?;
            slot.detail.set_foreground(Some(Paint::from(p.muted)))?;
        }
        Ok(())
    }

    pub fn refresh_site_prefs(&self, store: &SitePrefsStore) -> rustolonia::Result<()> {
        let mut items: Vec<(String, String, &'static str, SitePrefAction)> = Vec::new();
        for (origin, key, decision) in store.permission_entries() {
            let label = permission_display_label(&key);
            let state = match decision {
                SitePermissionDecision::Allow => "Allow",
                SitePermissionDecision::Deny => "Deny",
            };
            items.push((
                origin.clone(),
                format!("{label}: {state}"),
                "Remove",
                SitePrefAction::RevokePermission {
                    origin,
                    permission: key,
                },
            ));
        }
        for (origin, percent) in store.zoom_entries() {
            items.push((
                origin.clone(),
                format!("Zoom: {percent}%"),
                "Reset",
                SitePrefAction::ResetZoom(origin),
            ));
        }
        let has_any = !items.is_empty();
        self.site_prefs_empty.set_visible(!has_any)?;
        self.site_prefs_clear_all.set_visible(has_any)?;
        for (index, slot) in self.site_pref_slots.iter().enumerate() {
            if let Some((origin, detail, btn_label, action)) = items.get(index) {
                slot.origin.set_text(origin)?;
                slot.detail.set_text(detail)?;
                slot.remove.set_content_text(btn_label)?;
                *slot.action.borrow_mut() = Some(action.clone());
                slot.row.set_visible(true)?;
            } else {
                *slot.action.borrow_mut() = None;
                slot.row.set_visible(false)?;
            }
        }
        Ok(())
    }

    pub fn open(&self, settings: &Settings, scope: SettingsScope, top: f64, note: &str) -> rustolonia::Result<()> {
        let _guard = HydrateGuard::enter(&self.hydrating);
        self.root.set_margin(Thickness::new(0.0, top, 0.0, 0.0))?;
        let show_local = scope == SettingsScope::LocalServer;
        for group in &self.local_server_groups {
            group.set_visible(show_local)?;
        }
        self.theme_mode
            .set_selected_index(i32::try_from(settings.theme.index()).unwrap_or(0))?;
        self.startup
            .set_selected_index(i32::try_from(settings.startup.index()).unwrap_or(0))?;
        self.homepage.set_text(&settings.homepage)?;
        self.new_tab_url.set_text(&settings.new_tab_url)?;
        self.search_engine
            .set_selected_index(i32::try_from(settings.search_engine.index()).unwrap_or(0))?;
        self.custom_search_url.set_text(&settings.custom_search_url)?;
        self.show_home.set_checked(Some(settings.show_home_button))?;
        self.show_bookmarks_bar.set_checked(Some(settings.show_bookmarks_bar))?;
        self.proxy_server.set_text(&settings.proxy_server)?;
        self.proxy_bypass.set_text(&settings.proxy_bypass_list)?;
        self.allow_media.set_text(settings.allow_media.join(", "))?;
        self.allow_location.set_text(settings.allow_location.join(", "))?;
        self.idle_timeout.set_text(settings.idle_timeout_seconds.to_string())?;
        self.status.set_text(if note.is_empty() {
            "Changes are saved automatically."
        } else {
            note
        })?;
        self.root.set_visible(true)
    }

    pub fn set_status(&self, text: &str) -> rustolonia::Result<()> {
        self.status.set_text(text)
    }

    pub fn close(&self) -> rustolonia::Result<()> {
        self.root.set_visible(false)
    }
}

struct ProfileSlot {
    root: StackPanel,
    name: TextBlock,
    badge: TextBlock,
    open: Button,
    rename: Button,
    delete: Button,
    profile_name: Rc<RefCell<String>>,
}

/// Profiles switcher and CRUD manager.
pub struct ProfilesPanel {
    root: Border,
    theme_scope: ThemeVariantScope,
    title: TextBlock,
    slots: Vec<ProfileSlot>,
    new_name: TextBox,
    rename_input: TextBox,
    rename_target: Rc<RefCell<Option<String>>>,
    rename_row: StackPanel,
    status: TextBlock,
}

impl ProfilesPanel {
    pub fn new(scope: &AppScope, events: Rc<dyn Fn(OverlayEvent)>) -> rustolonia::Result<Self> {
        let list = StackPanel::new()?;
        list.set_orientation(Orientation::Vertical)?;
        list.set_spacing(6.0)?;

        let rename_target: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let rename_input = TextBox::new()?;
        rename_input.set_width(240.0)?;
        rename_input.set_placeholder_text("New profile name")?;
        let rename_confirm = Button::new()?;
        rename_confirm.set_content_text("Apply rename")?;
        let rename_cancel = Button::new()?;
        rename_cancel.set_content_text("Cancel")?;

        let rename_row = StackPanel::new()?;
        rename_row.set_orientation(Orientation::Horizontal)?;
        rename_row.set_spacing(6.0)?;
        rename_row.children()?.add(rename_input.clone())?;
        rename_row.children()?.add(rename_confirm.clone())?;
        rename_row.children()?.add(rename_cancel.clone())?;
        rename_row.set_visible(false)?;

        {
            let events = Rc::clone(&events);
            let rename_target = Rc::clone(&rename_target);
            let rename_input = rename_input.clone();
            let rename_row = rename_row.clone();
            rename_confirm.on_click(scope, move |()| {
                if let Some(old) = rename_target.borrow_mut().take() {
                    let new = rename_input.text().ok().flatten().unwrap_or_default().trim().to_owned();
                    let _ = rename_row.set_visible(false);
                    events(OverlayEvent::RenameProfile { old, new });
                }
            })?;
        }
        {
            let rename_target = Rc::clone(&rename_target);
            let rename_row = rename_row.clone();
            rename_cancel.on_click(scope, move |()| {
                *rename_target.borrow_mut() = None;
                let _ = rename_row.set_visible(false);
            })?;
        }

        let mut slots = Vec::with_capacity(PROFILE_SLOTS);
        for _ in 0..PROFILE_SLOTS {
            let name = label(13.0, INK, "")?;
            name.set_font_weight(FontWeight::Medium)?;
            name.set_width(150.0)?;
            name.set_vertical_alignment(VerticalAlignment::Center)?;

            let badge = label(11.0, MUTED, "")?;
            badge.set_width(80.0)?;
            badge.set_vertical_alignment(VerticalAlignment::Center)?;

            let profile_name = Rc::new(RefCell::new(String::new()));

            let open = Button::new()?;
            open.set_content_text("Open")?;
            {
                let events = Rc::clone(&events);
                let pname = Rc::clone(&profile_name);
                open.on_click(scope, move |()| {
                    let n = pname.borrow().clone();
                    if !n.is_empty() {
                        events(OverlayEvent::OpenProfile(n));
                    }
                })?;
            }

            let rename = Button::new()?;
            rename.set_content_text("Rename")?;
            {
                let pname = Rc::clone(&profile_name);
                let rename_target = Rc::clone(&rename_target);
                let rename_input = rename_input.clone();
                let rename_row = rename_row.clone();
                rename.on_click(scope, move |()| {
                    let n = pname.borrow().clone();
                    if !n.is_empty() {
                        *rename_target.borrow_mut() = Some(n.clone());
                        let _ = rename_input.set_text(&n);
                        let _ = rename_row.set_visible(true);
                    }
                })?;
            }

            let delete = Button::new()?;
            delete.set_content_text("Delete")?;
            {
                let events = Rc::clone(&events);
                let pname = Rc::clone(&profile_name);
                delete.on_click(scope, move |()| {
                    let n = pname.borrow().clone();
                    if !n.is_empty() {
                        events(OverlayEvent::DeleteProfile(n));
                    }
                })?;
            }

            let row = StackPanel::new()?;
            row.set_orientation(Orientation::Horizontal)?;
            row.set_spacing(6.0)?;
            row.children()?.add(name.clone())?;
            row.children()?.add(badge.clone())?;
            row.children()?.add(open.clone())?;
            row.children()?.add(rename.clone())?;
            row.children()?.add(delete.clone())?;
            row.set_visible(false)?;
            list.children()?.add(row.clone())?;

            slots.push(ProfileSlot {
                root: row,
                name,
                badge,
                open,
                rename,
                delete,
                profile_name,
            });
        }

        let scroll = ScrollViewer::new()?;
        scroll.set_max_height(260.0)?;
        scroll.set_content(&list)?;

        let new_name = TextBox::new()?;
        new_name.set_width(220.0)?;
        new_name.set_placeholder_text("New profile name (e.g. Work)")?;

        let create_btn = Button::new()?;
        create_btn.set_content_text("Create & Open")?;
        {
            let events = Rc::clone(&events);
            let new_name = new_name.clone();
            create_btn.on_click(scope, move |()| {
                let n = new_name.text().ok().flatten().unwrap_or_default().trim().to_owned();
                if !n.is_empty() {
                    let _ = new_name.set_text("");
                    events(OverlayEvent::CreateProfile(n));
                }
            })?;
        }

        let guest_btn = Button::new()?;
        guest_btn.set_content_text("Guest window")?;
        {
            let events = Rc::clone(&events);
            guest_btn.on_click(scope, move |()| events(OverlayEvent::NewGuestWindow))?;
        }

        let create_row = StackPanel::new()?;
        create_row.set_orientation(Orientation::Horizontal)?;
        create_row.set_spacing(8.0)?;
        create_row.children()?.add(new_name.clone())?;
        create_row.children()?.add(create_btn)?;
        create_row.children()?.add(guest_btn)?;

        let status = label(12.0, MUTED, "")?;

        let (header, title) = header_row(scope, "Profiles", 420.0, events)?;

        let column = StackPanel::new()?;
        column.set_orientation(Orientation::Vertical)?;
        column.set_spacing(12.0)?;
        column.children()?.add(header)?;
        column.children()?.add(scroll)?;
        column.children()?.add(rename_row.clone())?;
        column.children()?.add(create_row)?;
        column.children()?.add(status.clone())?;

        let (root, theme_scope) = themed_card(&column, Thickness::uniform(18.0), 500.0)?;
        Ok(Self {
            root,
            theme_scope,
            title,
            slots,
            new_name,
            rename_input,
            rename_target,
            rename_row,
            status,
        })
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let p = palette(theme);
        self.title.set_foreground(Some(Paint::from(p.ink)))?;
        self.status.set_foreground(Some(Paint::from(p.muted)))?;
        for slot in &self.slots {
            slot.name.set_foreground(Some(Paint::from(p.ink)))?;
            slot.badge.set_foreground(Some(Paint::from(p.muted)))?;
        }
        apply_card_theme(&self.root, &self.theme_scope, theme)
    }

    pub fn open(&self, profiles: &[ProfileRowInfo], top: f64, note: &str) -> rustolonia::Result<()> {
        self.root.set_margin(Thickness::new(16.0, top + 16.0, 16.0, 16.0))?;
        *self.rename_target.borrow_mut() = None;
        self.rename_row.set_visible(false)?;
        self.new_name.set_text("")?;
        self.rename_input.set_text("")?;
        self.refresh(profiles, note)?;
        self.root.set_visible(true)
    }

    pub fn refresh(&self, profiles: &[ProfileRowInfo], note: &str) -> rustolonia::Result<()> {
        for (index, slot) in self.slots.iter().enumerate() {
            match profiles.get(index) {
                Some(info) => {
                    slot.name.set_text(&info.name)?;
                    let badge_text = match (info.current, info.running) {
                        (true, _) => "current",
                        (false, true) => "running",
                        (false, false) => "",
                    };
                    slot.badge.set_text(badge_text)?;
                    *slot.profile_name.borrow_mut() = info.name.clone();
                    slot.open
                        .set_content_text(if info.current { "New window" } else { "Open" })?;
                    let mutable = info.name != "Default" && !info.running && !info.current;
                    slot.rename.set_visible(mutable)?;
                    slot.delete.set_visible(mutable)?;
                    slot.root.set_visible(true)?;
                }
                None => {
                    slot.profile_name.borrow_mut().clear();
                    slot.root.set_visible(false)?;
                }
            }
        }
        self.status.set_text(note)
    }

    pub fn close(&self) -> rustolonia::Result<()> {
        self.root.set_visible(false)
    }
}

struct ListRow {
    root: StackPanel,
    open_btn: Button,
    title: TextBlock,
    subtitle: TextBlock,
    url: Rc<RefCell<String>>,
}

/// Full-width searchable list page used for Bookmarks Manager and History.
pub struct UrlListPanel {
    root: Border,
    theme_scope: ThemeVariantScope,
    title: TextBlock,
    search: TextBox,
    folder_bar: StackPanel,
    folder_chips: Vec<(Button, Rc<RefCell<String>>)>,
    active_folder: Rc<RefCell<String>>,
    hydrating: Rc<Cell<bool>>,
    rows: Vec<ListRow>,
    empty: TextBlock,
}

impl UrlListPanel {
    pub fn new(
        scope: &AppScope,
        title_text: &str,
        action_label: &str,
        action_event: OverlayEvent,
        is_bookmarks: bool,
        events: Rc<dyn Fn(OverlayEvent)>,
    ) -> rustolonia::Result<Self> {
        let active_folder: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
        let hydrating = Rc::new(Cell::new(false));

        let search = TextBox::new()?;
        search.set_width(500.0)?;
        search.set_placeholder_text(if is_bookmarks {
            "Filter bookmarks\u{2026}"
        } else {
            "Search history\u{2026}"
        })?;
        {
            let events = Rc::clone(&events);
            let field = search.clone();
            let active_folder = Rc::clone(&active_folder);
            let hydrating = Rc::clone(&hydrating);
            search.on_text_changed(scope, move |()| {
                if hydrating.get() {
                    return;
                }
                let q = field.text().ok().flatten().unwrap_or_default();
                if is_bookmarks {
                    events(OverlayEvent::FilterBookmarks {
                        query: q,
                        folder: active_folder.borrow().clone(),
                    });
                } else {
                    events(OverlayEvent::FilterHistory(q));
                }
            })?;
        }

        let top_action = Button::new()?;
        top_action.set_content_text(action_label)?;
        {
            let events = Rc::clone(&events);
            top_action.on_click(scope, move |()| events(action_event.clone()))?;
        }

        let bar = StackPanel::new()?;
        bar.set_orientation(Orientation::Horizontal)?;
        bar.set_spacing(8.0)?;
        bar.children()?.add(search.clone())?;
        bar.children()?.add(top_action)?;

        let folder_bar = StackPanel::new()?;
        folder_bar.set_orientation(Orientation::Horizontal)?;
        folder_bar.set_spacing(6.0)?;
        folder_bar.set_visible(false)?;

        let mut folder_chips = Vec::with_capacity(FOLDER_CHIP_SLOTS);
        for _ in 0..FOLDER_CHIP_SLOTS {
            let chip = Button::new()?;
            chip.set_height(26.0)?;
            chip.set_padding(Thickness::new(10.0, 2.0, 10.0, 2.0))?;
            chip.set_font_size(12.0)?;
            chip.set_visible(false)?;
            let folder_value = Rc::new(RefCell::new(String::new()));
            {
                let events = Rc::clone(&events);
                let field = search.clone();
                let active_folder = Rc::clone(&active_folder);
                let folder_value = Rc::clone(&folder_value);
                chip.on_click(scope, move |()| {
                    let chosen = folder_value.borrow().clone();
                    *active_folder.borrow_mut() = chosen.clone();
                    let q = field.text().ok().flatten().unwrap_or_default();
                    events(OverlayEvent::FilterBookmarks {
                        query: q,
                        folder: chosen,
                    });
                })?;
            }
            folder_bar.children()?.add(chip.clone())?;
            folder_chips.push((chip, folder_value));
        }

        let list = StackPanel::new()?;
        list.set_orientation(Orientation::Vertical)?;
        list.set_spacing(4.0)?;

        let empty = label(
            12.0,
            MUTED,
            if is_bookmarks {
                "No matching bookmarks."
            } else {
                "No matching history entries."
            },
        )?;
        empty.set_visible(false)?;
        list.children()?.add(empty.clone())?;

        let mut rows = Vec::with_capacity(LIST_SLOTS);
        for _ in 0..LIST_SLOTS {
            let title = label(13.0, INK, "")?;
            let subtitle = label(11.0, MUTED, "")?;
            let info = StackPanel::new()?;
            info.set_orientation(Orientation::Vertical)?;
            info.set_spacing(2.0)?;
            info.set_width(580.0)?;
            info.children()?.add(title.clone())?;
            info.children()?.add(subtitle.clone())?;

            let url = Rc::new(RefCell::new(String::new()));

            let open_btn = Button::new()?;
            open_btn.set_content(&info)?;
            open_btn.set_horizontal_content_alignment(HorizontalAlignment::Left)?;
            open_btn.set_padding(Thickness::new(10.0, 6.0, 10.0, 6.0))?;
            open_btn.set_background(Some(Paint::from(ROW_BG)))?;
            {
                let events = Rc::clone(&events);
                let url = Rc::clone(&url);
                open_btn.on_click(scope, move |()| {
                    let target = url.borrow().clone();
                    if !target.is_empty() {
                        events(OverlayEvent::OpenUrl {
                            url: target,
                            new_tab: false,
                        });
                    }
                })?;
            }

            let tab_btn = Button::new()?;
            tab_btn.set_content_text("+")?;
            tab_btn.set_tool_tip_tip("Open in new tab")?;
            tab_btn.set_min_width(32.0)?;
            {
                let events = Rc::clone(&events);
                let url = Rc::clone(&url);
                tab_btn.on_click(scope, move |()| {
                    let target = url.borrow().clone();
                    if !target.is_empty() {
                        events(OverlayEvent::OpenUrl {
                            url: target,
                            new_tab: true,
                        });
                    }
                })?;
            }

            let del_btn = Button::new()?;
            del_btn.set_content_text("\u{2715}")?;
            del_btn.set_tool_tip_tip("Remove")?;
            del_btn.set_min_width(32.0)?;
            {
                let events = Rc::clone(&events);
                let url = Rc::clone(&url);
                del_btn.on_click(scope, move |()| {
                    let target = url.borrow().clone();
                    if !target.is_empty() {
                        if is_bookmarks {
                            events(OverlayEvent::RemoveBookmark(target));
                        } else {
                            events(OverlayEvent::RemoveHistory(target));
                        }
                    }
                })?;
            }

            let row = StackPanel::new()?;
            row.set_orientation(Orientation::Horizontal)?;
            row.set_spacing(6.0)?;
            row.children()?.add(open_btn.clone())?;
            row.children()?.add(tab_btn)?;
            row.children()?.add(del_btn)?;
            row.set_visible(false)?;
            list.children()?.add(row.clone())?;

            rows.push(ListRow {
                root: row,
                open_btn,
                title,
                subtitle,
                url,
            });
        }

        let (header, title) = header_row(scope, title_text, 680.0, events)?;

        let container = StackPanel::new()?;
        container.set_orientation(Orientation::Vertical)?;
        container.set_spacing(12.0)?;
        container.set_width(740.0)?;
        container.set_horizontal_alignment(HorizontalAlignment::Center)?;
        container.set_margin(Thickness::new(24.0, 24.0, 24.0, 32.0))?;
        container.children()?.add(header)?;
        container.children()?.add(bar)?;
        container.children()?.add(folder_bar.clone())?;
        container.children()?.add(list)?;

        let scroll = ScrollViewer::new()?;
        scroll.set_content(&container)?;

        let (root, theme_scope) = themed_page(&scroll)?;
        Ok(Self {
            root,
            theme_scope,
            title,
            search,
            folder_bar,
            folder_chips,
            active_folder,
            hydrating,
            rows,
            empty,
        })
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let p = palette(theme);
        self.title.set_foreground(Some(Paint::from(p.ink)))?;
        self.empty.set_foreground(Some(Paint::from(p.muted)))?;
        for row in &self.rows {
            row.title.set_foreground(Some(Paint::from(p.ink)))?;
            row.subtitle.set_foreground(Some(Paint::from(p.muted)))?;
            row.open_btn.set_background(Some(Paint::from(p.surface)))?;
        }
        apply_page_theme(&self.root, &self.theme_scope, theme)
    }

    pub fn open_bookmarks(&self, items: &[Bookmark], folders: &[String], top: f64) -> rustolonia::Result<()> {
        let _guard = HydrateGuard::enter(&self.hydrating);
        self.root.set_margin(Thickness::new(0.0, top, 0.0, 0.0))?;
        self.active_folder.borrow_mut().clear();
        self.search.set_text("")?;
        self.refresh_bookmarks(items, folders)?;
        self.root.set_visible(true)
    }

    pub fn refresh_bookmarks(&self, items: &[Bookmark], folders: &[String]) -> rustolonia::Result<()> {
        let selected = self.active_folder.borrow().clone();
        if folders.is_empty() {
            self.folder_bar.set_visible(false)?;
        } else {
            self.folder_bar.set_visible(true)?;
            for (index, (chip, slot)) in self.folder_chips.iter().enumerate() {
                if index == 0 {
                    let label = if selected.is_empty() { "\u{2713} All" } else { "All" };
                    chip.set_content_text(label)?;
                    slot.borrow_mut().clear();
                    chip.set_visible(true)?;
                } else if let Some(folder) = folders.get(index - 1) {
                    let label = if selected.eq_ignore_ascii_case(folder) {
                        format!("\u{2713} {folder}")
                    } else {
                        folder.clone()
                    };
                    chip.set_content_text(&label)?;
                    *slot.borrow_mut() = folder.clone();
                    chip.set_visible(true)?;
                } else {
                    slot.borrow_mut().clear();
                    chip.set_visible(false)?;
                }
            }
        }

        for (index, row) in self.rows.iter().enumerate() {
            match items.get(index) {
                Some(bm) => {
                    let title = if bm.title.is_empty() { &bm.url } else { &bm.title };
                    row.title.set_text(title)?;
                    let subtitle = if bm.folder.is_empty() {
                        bm.url.clone()
                    } else {
                        format!("[{}]  {}", bm.folder, bm.url)
                    };
                    row.subtitle.set_text(&subtitle)?;
                    *row.url.borrow_mut() = bm.url.clone();
                    row.root.set_visible(true)?;
                }
                None => {
                    row.url.borrow_mut().clear();
                    row.root.set_visible(false)?;
                }
            }
        }
        self.empty.set_visible(items.is_empty())
    }

    pub fn open_history(&self, items: &[HistoryEntry], top: f64) -> rustolonia::Result<()> {
        let _guard = HydrateGuard::enter(&self.hydrating);
        self.root.set_margin(Thickness::new(0.0, top, 0.0, 0.0))?;
        self.search.set_text("")?;
        self.refresh_history(items)?;
        self.root.set_visible(true)
    }

    pub fn refresh_history(&self, items: &[HistoryEntry]) -> rustolonia::Result<()> {
        for (index, row) in self.rows.iter().enumerate() {
            match items.get(index) {
                Some(entry) => {
                    let title = if entry.title.is_empty() {
                        &entry.url
                    } else {
                        &entry.title
                    };
                    row.title.set_text(title)?;
                    row.subtitle
                        .set_text(format_history_subtitle(&entry.url, entry.visit_count))?;
                    *row.url.borrow_mut() = entry.url.clone();
                    row.root.set_visible(true)?;
                }
                None => {
                    row.url.borrow_mut().clear();
                    row.root.set_visible(false)?;
                }
            }
        }
        self.empty.set_visible(items.is_empty())
    }

    pub fn query(&self) -> String {
        self.search.text().ok().flatten().unwrap_or_default()
    }

    pub fn active_folder(&self) -> String {
        self.active_folder.borrow().clone()
    }

    pub fn close(&self) -> rustolonia::Result<()> {
        self.root.set_visible(false)
    }
}

/// Clear Browsing Data dialog (`Ctrl+Shift+Delete`).
pub struct ClearDataPanel {
    root: Border,
    theme_scope: ThemeVariantScope,
    title: TextBlock,
    warning: TextBlock,
    history: CheckBox,
    downloads: CheckBox,
    session: CheckBox,
    site_prefs: CheckBox,
    cache_and_cookies: CheckBox,
    status: TextBlock,
}

impl ClearDataPanel {
    pub fn new(scope: &AppScope, events: Rc<dyn Fn(OverlayEvent)>) -> rustolonia::Result<Self> {
        let history = CheckBox::new()?;
        history.set_content_text("Browsing history")?;
        history.set_checked(Some(true))?;

        let downloads = CheckBox::new()?;
        downloads.set_content_text("Download history")?;
        downloads.set_checked(Some(true))?;

        let session = CheckBox::new()?;
        session.set_content_text("Saved open tabs (session restore)")?;
        session.set_checked(Some(true))?;

        let site_prefs = CheckBox::new()?;
        site_prefs.set_content_text("Site permissions and zoom levels")?;
        site_prefs.set_checked(Some(false))?;

        let cache_and_cookies = CheckBox::new()?;
        cache_and_cookies.set_content_text("Cookies, cache & site storage (local CEF profile data)")?;
        cache_and_cookies.set_checked(Some(false))?;

        let warning = label(
            12.0,
            WARNING_INK,
            "Bookmarks and settings are preserved. Cookie/cache files locked by a running profile can be cleared after closing it.",
        )?;
        warning.set_text_wrapping(TextWrapping::Wrap)?;

        let status = label(12.0, MUTED, "")?;

        let clear = Button::new()?;
        clear.set_content_text("Clear data")?;
        clear.set_min_width(100.0)?;
        {
            let events = Rc::clone(&events);
            let history = history.clone();
            let downloads = downloads.clone();
            let session = session.clone();
            let site_prefs = site_prefs.clone();
            let cache_and_cookies = cache_and_cookies.clone();
            clear.on_click(scope, move |()| {
                events(OverlayEvent::ClearData(ClearDataOptions {
                    history: history.is_checked().ok().flatten().unwrap_or(false),
                    downloads: downloads.is_checked().ok().flatten().unwrap_or(false),
                    session: session.is_checked().ok().flatten().unwrap_or(false),
                    site_prefs: site_prefs.is_checked().ok().flatten().unwrap_or(false),
                    cache_and_cookies: cache_and_cookies.is_checked().ok().flatten().unwrap_or(false),
                }));
            })?;
        }

        let cancel = Button::new()?;
        cancel.set_content_text("Cancel")?;
        cancel.set_min_width(80.0)?;
        {
            let events = Rc::clone(&events);
            cancel.on_click(scope, move |()| events(OverlayEvent::ClosePanel))?;
        }

        let actions = StackPanel::new()?;
        actions.set_orientation(Orientation::Horizontal)?;
        actions.set_spacing(8.0)?;
        actions.set_horizontal_alignment(HorizontalAlignment::Right)?;
        actions.children()?.add(cancel)?;
        actions.children()?.add(clear)?;

        let (header, title) = header_row(scope, "Clear browsing data", 380.0, events)?;

        let column = StackPanel::new()?;
        column.set_orientation(Orientation::Vertical)?;
        column.set_spacing(10.0)?;
        column.children()?.add(header)?;
        column.children()?.add(history.clone())?;
        column.children()?.add(downloads.clone())?;
        column.children()?.add(session.clone())?;
        column.children()?.add(site_prefs.clone())?;
        column.children()?.add(cache_and_cookies.clone())?;
        column.children()?.add(warning.clone())?;
        column.children()?.add(status.clone())?;
        column.children()?.add(actions)?;

        let (root, theme_scope) = themed_card(&column, Thickness::uniform(18.0), 460.0)?;
        Ok(Self {
            root,
            theme_scope,
            title,
            warning,
            history,
            downloads,
            session,
            site_prefs,
            cache_and_cookies,
            status,
        })
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        let p = palette(theme);
        self.title.set_foreground(Some(Paint::from(p.ink)))?;
        self.warning.set_foreground(Some(Paint::from(p.warning)))?;
        self.status.set_foreground(Some(Paint::from(p.muted)))?;
        for check in [
            &self.history,
            &self.downloads,
            &self.session,
            &self.site_prefs,
            &self.cache_and_cookies,
        ] {
            check.set_foreground(Some(Paint::from(p.ink)))?;
        }
        apply_card_theme(&self.root, &self.theme_scope, theme)
    }

    pub fn open(&self, top: f64, scope: ClearScope, note: &str) -> rustolonia::Result<()> {
        self.root.set_margin(Thickness::new(16.0, top + 16.0, 16.0, 16.0))?;
        self.history.set_checked(Some(true))?;
        self.downloads.set_checked(Some(true))?;
        self.session.set_checked(Some(true))?;
        self.site_prefs.set_checked(Some(false))?;
        self.cache_and_cookies.set_checked(Some(false))?;
        match scope {
            ClearScope::LocalProfile => {
                self.cache_and_cookies.set_visible(true)?;
                self.warning.set_text(
                    "Bookmarks and settings are preserved. Cookie/cache files locked by a running profile can be cleared after closing it.",
                )?;
            }
            ClearScope::ClientOnly => {
                self.cache_and_cookies.set_visible(false)?;
                self.warning.set_text(
                    "Bookmarks and settings are preserved. Cookies, cache, and site storage live on the remote server and cannot be cleared here.",
                )?;
            }
        }
        self.status.set_text(note)?;
        self.root.set_visible(true)
    }

    pub fn set_status(&self, text: &str) -> rustolonia::Result<()> {
        self.status.set_text(text)
    }

    pub fn close(&self) -> rustolonia::Result<()> {
        self.root.set_visible(false)
    }
}

/// Coordinates all browser overlays and guarantees at most one panel is open at a time.
pub struct Overlays {
    root: Panel,
    pub bookmarks_bar: BookmarksBar,
    pub new_tab: NewTabView,
    pub omnibox: OmniboxPopup,
    pub menu: BrowserMenu,
    pub bookmark_popover: BookmarkPopover,
    pub settings: SettingsPanel,
    pub profiles: ProfilesPanel,
    pub bookmarks: UrlListPanel,
    pub history: UrlListPanel,
    pub clear_data: ClearDataPanel,
    pub tooltip: HoverTooltip,
    active_panel: Rc<Cell<Option<PanelKind>>>,
}

impl Overlays {
    pub fn new(scope: &AppScope, data_root: &FsPath, events: Rc<dyn Fn(OverlayEvent)>) -> rustolonia::Result<Self> {
        let bookmarks_bar = BookmarksBar::new(scope, Rc::clone(&events))?;
        let new_tab = NewTabView::new(scope, data_root, Rc::clone(&events))?;
        let omnibox = OmniboxPopup::new(scope, Rc::clone(&events))?;
        let menu = BrowserMenu::new(scope, Rc::clone(&events))?;
        let bookmark_popover = BookmarkPopover::new(scope, Rc::clone(&events))?;
        let settings = SettingsPanel::new(scope, Rc::clone(&events))?;
        let profiles = ProfilesPanel::new(scope, Rc::clone(&events))?;
        let bookmarks = UrlListPanel::new(
            scope,
            "Bookmarks",
            "Bookmark current page",
            OverlayEvent::ToggleBookmarkCurrent,
            true,
            Rc::clone(&events),
        )?;
        let history = UrlListPanel::new(
            scope,
            "History",
            "Clear browsing data\u{2026}",
            OverlayEvent::OpenClearData,
            false,
            Rc::clone(&events),
        )?;
        let clear_data = ClearDataPanel::new(scope, Rc::clone(&events))?;
        let tooltip = HoverTooltip::new()?;

        let root = Panel::new()?;
        // New Tab Page sits at the bottom of the overlay stack so popups, bookmarks bar, and panels render above it.
        root.children()?.add(new_tab.root().clone())?;
        root.children()?.add(bookmarks_bar.root().clone())?;
        root.children()?.add(settings.root.clone())?;
        root.children()?.add(bookmarks.root.clone())?;
        root.children()?.add(history.root.clone())?;
        root.children()?.add(profiles.root.clone())?;
        root.children()?.add(clear_data.root.clone())?;
        root.children()?.add(bookmark_popover.root.clone())?;
        root.children()?.add(omnibox.root().clone())?;
        root.children()?.add(tooltip.root().clone())?;

        // Escape inside any modal overlay closes it cleanly.
        {
            let events = Rc::clone(&events);
            root.on_key_down(scope, move |args| {
                if args.key == Key::Escape && args.key_modifiers == KeyModifiers::NONE {
                    events(OverlayEvent::ClosePanel);
                    args.handled = true;
                }
            })?;
        }

        Ok(Self {
            root,
            bookmarks_bar,
            new_tab,
            omnibox,
            menu,
            bookmark_popover,
            settings,
            profiles,
            bookmarks,
            history,
            clear_data,
            tooltip,
            active_panel: Rc::new(Cell::new(None)),
        })
    }

    pub fn set_theme(&self, theme: Theme) -> rustolonia::Result<()> {
        self.bookmarks_bar.set_theme(theme)?;
        self.new_tab.set_theme(theme)?;
        self.omnibox.set_theme(theme)?;
        self.bookmark_popover.set_theme(theme)?;
        self.settings.set_theme(theme)?;
        self.profiles.set_theme(theme)?;
        self.bookmarks.set_theme(theme)?;
        self.history.set_theme(theme)?;
        self.clear_data.set_theme(theme)?;
        self.tooltip.set_theme(theme)
    }

    pub fn root(&self) -> &Panel {
        &self.root
    }

    pub fn active_panel(&self) -> Option<PanelKind> {
        self.active_panel.get()
    }

    /// Closes whichever modal panel is currently open; returns whether one was closed.
    pub fn close_panel(&self) -> rustolonia::Result<bool> {
        let Some(kind) = self.active_panel.take() else {
            return Ok(false);
        };
        match kind {
            PanelKind::Settings => self.settings.close()?,
            PanelKind::Profiles => self.profiles.close()?,
            PanelKind::Bookmarks => self.bookmarks.close()?,
            PanelKind::History => self.history.close()?,
            PanelKind::ClearData => self.clear_data.close()?,
            PanelKind::BookmarkPopover => self.bookmark_popover.close()?,
        }
        Ok(true)
    }

    pub fn set_active_panel(&self, kind: PanelKind) -> rustolonia::Result<()> {
        self.close_panel()?;
        self.active_panel.set(Some(kind));
        Ok(())
    }
}

fn format_history_subtitle(url: &str, visit_count: u64) -> String {
    let unit = if visit_count == 1 { "visit" } else { "visits" };
    format!("{url}  \u{00B7}  {visit_count} {unit}")
}

#[cfg(test)]
mod tests {
    use super::format_history_subtitle;

    #[test]
    fn history_subtitle_uses_singular_for_one_visit() {
        assert_eq!(
            format_history_subtitle("https://example.com/", 1),
            "https://example.com/  \u{00B7}  1 visit"
        );
        assert_eq!(
            format_history_subtitle("https://example.com/", 2),
            "https://example.com/  \u{00B7}  2 visits"
        );
        assert_eq!(
            format_history_subtitle("https://example.com/", 0),
            "https://example.com/  \u{00B7}  0 visits"
        );
    }
}
