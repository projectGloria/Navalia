//! Minimal macOS-style menu bar across the top of the screen.
//!
//! Hiding the Windows taskbar also hides its clock and status area; this bar
//! brings them back: the name of the app in front, the battery, a control
//! center button (opens the Windows quick settings: network, volume,
//! brightness) and the date and time (opens the notification center).
//!
//! Cost while idle: one timer that fires once a minute, on the minute, to
//! redraw the clock. Everything else is event-driven.
//!
//! With auto-hide on, the bar reserves no space and stays off screen. Resting
//! the pointer briefly at the top edge reveals it.
//!
//! Status items, right to left as on a Mac: clock, control center, search,
//! network, volume, battery, then Task View and Widgets. Search, Task View and
//! Widgets appear only if the user has them on the Windows taskbar. Network
//! and volume changes arrive through separate notifications; nothing polls.

use anyhow::Result;
use navalia_config::{AiProvider, AiUsagePosition, IslandStyle, Language};
use navalia_shell::{
    accessories::{Kind as AccessoryKind, Snapshot as AccessorySnapshot},
    appbar::AppBar,
    launcher,
    overflow::{OverflowIcon, same_tip},
    status::{self, AudioWatch, Network, NetworkWatch, Privacy, TaskbarButtons, Volume},
    system::{self, Battery},
    tray::{IconKey, TrayClick, TrayHost, TrayIcon},
    watch::RegistryWatch,
};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    UI::{
        Color,
        Composition::{
            CompositionBatchTypes, CompositionBrush, CompositionRoundedRectangleGeometry,
            CompositionScopedBatch, CompositionStretch, CompositionSurfaceBrush, Compositor,
            ContainerVisual, Desktop::DesktopWindowTarget, ShapeVisual, SpriteVisual,
            VisualCollection,
        },
    },
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SYSTEMTIME, WPARAM},
        Graphics::Dwm::{DWMWA_USE_HOSTBACKDROPBRUSH, DwmSetWindowAttribute},
        System::{
            LibraryLoader::GetModuleHandleW, SystemInformation::GetLocalTime,
            WinRT::Composition::ICompositorDesktopInterop,
        },
        UI::Input::KeyboardAndMouse::{
            GetCapture, GetDoubleClickTime, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT,
            TrackMouseEvent,
        },
        UI::WindowsAndMessaging::{
            CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA,
            GetCursorPos, GetWindowLongPtrW, HHOOK, HWND_TOP, HWND_TOPMOST, IDC_ARROW, IsWindow,
            KillTimer, LoadCursorW, MA_NOACTIVATE, MSLLHOOKSTRUCT, PBT_POWERSETTINGCHANGE,
            PostMessageW, RegisterClassW, SWP_NOZORDER, SetCursor, SetTimer, SetWindowLongPtrW,
            SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WINDOWPOS, WM_APP,
            WM_CAPTURECHANGED, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MOUSEACTIVATE,
            WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
            WM_SETTINGCHANGE, WM_TIMECHANGE, WM_TIMER, WM_WINDOWPOSCHANGING, WM_XBUTTONDOWN,
            WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_POPUP,
        },
    },
    core::{BOOL, Interface, h, w},
};
use windows_numerics::{Vector2, Vector3};

use crate::{
    accessories, app,
    appearance::{self, Material},
    bluetooth, edge_watch,
    gfx::{Gfx, Ink, LabelBrush},
    mascot,
    scene::Theme,
    strings,
    usage::{
        self, ActiveProviders, Monitor as UsageMonitor, Provider, ProviderUsage, Snapshot, State,
    },
};

// Logical pixels.
const HEIGHT: f32 = 28.0;
const SIDE_MARGIN: f32 = 14.0;
const ITEM_GAP: f32 = 16.0;
/// Extra clickable room around an item.
const HIT_SLOP: f32 = 7.0;

const VOLUME_CAPTURE_LOST: u32 = WM_APP + 31;
const AUDIO_CHANGED: u32 = WM_APP + 32;
const AUDIO_TICK: u32 = WM_APP + 33;
const BLUETOOTH_CHANGED: u32 = WM_APP + 34;
const TRAY_ICONS_CHANGED: u32 = WM_APP + 35;
pub(crate) const HIDDEN_ICONS_KEY: &str = "hidden_icons";
const TRAY_DRAG_TIMER: usize = 8;
const INPUT_LANG_TIMER: usize = 9;
const INPUT_LANG_CHECK_MS: u32 = 400;
const INPUT_LANG_RECHECK_MS: u32 = 60;
const VOLUME_TIMER: usize = 4;
/// The system monitor's samples (issue #64): every 2 s while it shows, and
/// a first one soon after it appears.
const MONITOR_TIMER: usize = 6;
const MONITOR_EVERY_MS: u32 = 2_000;
const MONITOR_FIRST_MS: u32 = 500;
/// Its two lines per column, smaller than the bar's text so both fit.
const MONITOR_FONT: f32 = 10.0;
/// How far each line reaches past the middle of the bar, in logical pixels.
const MONITOR_TUCK: f32 = 1.0;
const MONITOR_COLUMN_GAP: f32 = 8.0;
/// The network lost this long is worth a word from the mascot; shorter
/// drops (Wi-Fi roaming, a router restarting) say nothing.
const NETWORK_TIMER: usize = 7;
const OFFLINE_GRACE: Duration = Duration::from_secs(8);
const ACCESSORIES_CHANGED: u32 = WM_APP + 30;

const CLOCK_TIMER: usize = 1;
const POINTER_TIMER: usize = 2;
const POINTER_CHECK_MS: u32 = 100;
const POINTER_IDLE_MS: u32 = 200;
const HIDE_ANIMATION_TIMER: usize = 3;
const REVEAL_MS: u32 = 180;
const HIDE_MS: u32 = 130;
// Recovery only; normal completion comes from the compositor, not this timer.
const HIDE_FALLBACK_MS: u32 = HIDE_MS + 250;
const HIDE_ANIMATION_DONE: u32 = WM_APP + 29;
const ISLAND_EXPANDED_WIDTH: f32 = 440.0;
const ISLAND_ROW_HEIGHT: f32 = 118.0;
/// The AI tools strip and the shelf share these, so their icons match.
const STRIP_ICON: f32 = 16.0;
const STRIP_ICON_MIN: f32 = 12.0;
const STRIP_ITEM_GAP: f32 = 14.0;
const STRIP_DIVIDER_HEIGHT: f32 = 11.0;
/// Room between the shelf and its neighbours (the dock, the AI usage island).
const SHELF_EDGE_GAP: f32 = 12.0;
/// Shelf icons are read once at this side and scaled to the bar's.
const SHELF_ICON_LOAD: u32 = 48;
/// How a shelf item's right-click menu names it: this, then its path.
pub const SHELF_KEY_PREFIX: &str = "shelf:";
const PANEL_GAP: f32 = 5.0;
/// The corner of Windows 11 menus, which the panels are drawn like.
const PANEL_RADIUS: f32 = 8.0;
const PANEL_SHADOW_MARGIN: f32 = 20.0;
const WM_POWERBROADCAST: u32 = 0x0218;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// AppBar notifications need a message id; the bar ignores them.
#[allow(dead_code)]
const APPBAR_CALLBACK: u32 = WM_APP + 20;
/// Posted by the network watch; audio uses its own coalesced notification.
const STATUS_CHANGED: u32 = WM_APP + 21;
/// Posted by the bar to itself to update from the message loop.
const TICK: u32 = WM_APP + 22;
const USAGE_CHANGED: u32 = WM_APP + 23;
const DISMISS_ISLAND: u32 = WM_APP + 24;
/// Privacy activity or the user's taskbar preferences changed.
const REGISTRY_CHANGED: u32 = WM_APP + 25;
/// `wParam` of WM_SETTINGCHANGE when the work area changes, which every
/// AppBar reservation (the dock's, this bar's) causes.
const SPI_SETWORKAREA: usize = 0x002F;
/// A `TICK` is already posted.
static TICK_PENDING: AtomicBool = AtomicBool::new(false);
static AUDIO_TICK_PENDING: AtomicBool = AtomicBool::new(false);
static TRAY_DRAGGING: AtomicBool = AtomicBool::new(false);
static TRIGGERS_LEFT: AtomicI32 = AtomicI32::new(0);
static TRIGGERS_RIGHT: AtomicI32 = AtomicI32::new(0);
static PANEL_LEFT: AtomicI32 = AtomicI32::new(0);
static PANEL_RIGHT: AtomicI32 = AtomicI32::new(0);
static BAR_TOP: AtomicI32 = AtomicI32::new(0);
static BAR_BOTTOM: AtomicI32 = AtomicI32::new(0);
static PANEL_TOP: AtomicI32 = AtomicI32::new(0);
static PANEL_BOTTOM: AtomicI32 = AtomicI32::new(0);
static DOCK_LEFT: AtomicI32 = AtomicI32::new(0);
static DOCK_RIGHT: AtomicI32 = AtomicI32::new(0);
/// The hook exists only while the island is expanded.
static ISLAND_HOOK_WINDOW: AtomicIsize = AtomicIsize::new(0);
/// The bar is laid out in one space that has an open panel above the bar
/// (`MenuBar::visual_height` tall). Each window shows part of it: the bar's
/// window starts this far down, and the panel's window at `PANEL_WINDOW_X`,
/// `PANEL_WINDOW_Y`. Their mouse messages are mapped back into that space.
static BAR_WINDOW_Y: AtomicI32 = AtomicI32::new(0);
static PANEL_WINDOW_X: AtomicI32 = AtomicI32::new(0);
static PANEL_WINDOW_Y: AtomicI32 = AtomicI32::new(0);
/// Segoe Fluent Icons code points.
pub(crate) mod glyph {
    pub const ETHERNET: char = '\u{E839}';
    pub const OFFLINE: char = '\u{F384}';
    pub const VOLUME: [char; 4] = ['\u{E992}', '\u{E993}', '\u{E994}', '\u{E995}'];
    pub const MUTE: char = '\u{E74F}';
    pub const SEARCH: char = '\u{E721}';
    pub const TASK_VIEW: char = '\u{E7C4}';
    /// The taskbar's "show hidden icons" arrow.
    pub const HIDDEN_ICONS: char = '\u{E70E}';
    pub const MICROPHONE: char = '\u{E720}';
    pub const CAMERA: char = '\u{E722}';
    pub const MOUSE: char = '\u{E962}';
    pub const HEADSET: char = '\u{E95B}';
    pub const BLUETOOTH: char = '\u{E702}';
    /// The bell of the Windows 11 notification center ("Ringer").
    pub const NOTIFICATIONS: char = '\u{EA8F}';
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    AccessoryIndicator,
    QuickSettings,
    Notifications,
    /// The clock: the user's own target, or the notification center.
    Clock,
    /// The battery: power settings.
    Power,
    /// The Wi-Fi, Ethernet or offline icon: the list of networks.
    Network,
    Sound,
    Search,
    TaskView,
    HiddenIcons,
    InputLanguage,
    Microphone,
    Camera,
    Bluetooth,
    /// The system monitor: Task Manager, which lists what uses each.
    SystemMonitor,
    /// A live Windows 11 notification-area icon.
    TrayItem(usize),
    /// A file, folder or program on the user's shelf (`Look::shelf`).
    ShelfItem(usize),
}

impl Action {
    /// The name `Config::menu_bar_hidden_items` uses for this built-in item.
    /// Tray icons use `TrayIcon::preference_key` instead.
    pub(super) fn preference_key(self) -> Option<&'static str> {
        Some(match self {
            Self::AccessoryIndicator => "accessories",
            Self::QuickSettings => "control_center",
            Self::Notifications => "notifications",
            Self::Clock => "clock",
            Self::Power => "battery",
            Self::Network => "network",
            Self::Sound => "volume",
            Self::Search => "search",
            Self::TaskView => "task_view",
            Self::HiddenIcons => HIDDEN_ICONS_KEY,
            Self::InputLanguage => "input_language",
            Self::Microphone => "microphone",
            Self::Camera => "camera",
            Self::Bluetooth => "bluetooth",
            Self::SystemMonitor => "system_monitor",
            Self::TrayItem(_) | Self::ShelfItem(_) => return None,
        })
    }
}

/// What a right click on a menu bar icon offers (see `MenuBar::item_menu_at`).
pub struct ItemMenu {
    /// The entry `Config::menu_bar_hidden_items` gets if the user hides it.
    pub key: String,
    /// The tray icon that receives ordinary right-clicks.
    pub tray: Option<TrayIcon>,
    /// Where the menu opens, in screen pixels.
    pub anchor: POINT,
    /// Screen coordinates for the tray callback.
    pub pointer: (i32, i32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiUsageSettings {
    pub position: AiUsagePosition,
    pub interval_minutes: u32,
    pub only_running: bool,
    pub providers: Vec<AiProvider>,
}

impl Default for AiUsageSettings {
    fn default() -> Self {
        Self {
            position: AiUsagePosition::Right,
            interval_minutes: 5,
            only_running: false,
            providers: vec![
                AiProvider::Claude,
                AiProvider::Codex,
                AiProvider::Antigravity,
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuBarWidgets {
    pub island_style: IslandStyle,
    /// The notification bell at the right end (`Config::menu_bar_notifications`).
    pub notifications: bool,
    /// CPU, memory and network speed (`Config::menu_bar_system_monitor`).
    pub system_monitor: bool,
}

impl Default for MenuBarWidgets {
    fn default() -> Self {
        Self {
            island_style: IslandStyle::Notch,
            notifications: false,
            system_monitor: false,
        }
    }
}

struct TrayDragPreview {
    window: HWND,
    _target: DesktopWindowTarget,
    side: i32,
}

impl Drop for TrayDragPreview {
    fn drop(&mut self) {
        // SAFETY: The preview owns this window on the UI thread.
        unsafe {
            let _ = DestroyWindow(self.window);
        }
    }
}

pub(crate) enum TrayDrop {
    Reorder(Vec<String>),
    Overflow(String),
}

/// One thing on the user's shelf (`Config::menu_bar_shelf`).
#[derive(Clone, Debug)]
pub(super) struct ShelfItem {
    pub(super) path: String,
    /// The program it runs (`discord.exe`, lowercase), to find its tray
    /// icon; `None` for folders and documents.
    pub(super) program: Option<String>,
    pub(super) icon: Option<Arc<navalia_shell::icons::IconImage>>,
}

impl PartialEq for ShelfItem {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
            && self.program == other.program
            && match (&self.icon, &other.icon) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

/// The program a shelf entry runs: an `.exe` itself, or the one a shortcut
/// opens. Lowercase file name only, as `TrayIcon::program` has it.
pub(super) fn shelf_program(path: &str) -> Option<String> {
    let target = if path.to_ascii_lowercase().ends_with(".lnk") {
        navalia_shell::pins::shortcut_target(std::path::Path::new(path))?
    } else {
        path.to_owned()
    };
    navalia_shell::tracker::is_program(&target)
        .then(|| {
            std::path::Path::new(&target)
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
        })
        .flatten()
}

/// Whether a shelf item stands for `icon`'s app, so the tray need not show it.
pub(super) fn shelf_claims(shelf: &[ShelfItem], icon: &TrayIcon) -> bool {
    shelf.iter().any(|item| item.claims(icon))
}

impl ShelfItem {
    fn claims(&self, icon: &TrayIcon) -> bool {
        match &self.program {
            Some(program) => !program.is_empty() && *program == icon.program,
            None => self
                .script()
                .is_some_and(|script| names_script(&icon.tip, &script)),
        }
    }

    /// The file name of a script or document (`leftright.ahk`, lowercase): its
    /// icon belongs to the program that runs it, but is named after it.
    fn script(&self) -> Option<String> {
        let path = std::path::Path::new(&self.path);
        (self.program.is_none() && path.extension().is_some())
            .then(|| path.file_name())
            .flatten()
            .map(|name| name.to_string_lossy().to_lowercase())
    }
}

/// Whether a tooltip starts with the file name `script`.
fn names_script(tip: &str, script: &str) -> bool {
    tip.trim_start()
        .to_lowercase()
        .strip_prefix(script)
        .is_some_and(|rest| !rest.starts_with(char::is_alphanumeric))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Explorer joins an icon's description and its tooltip, which often both start
/// with the app's name ("App - Ready. App - Busy"): the name is enough then.
fn overflow_label(name: &str) -> String {
    let line = name.lines().next().unwrap_or_default().trim();
    match line.split_once(" - ") {
        Some((app, rest)) if !app.is_empty() && rest.contains(app) => app.to_owned(),
        _ => line.to_owned(),
    }
}

/// Tells which of Explorer's tray icons (`navalia_shell::overflow`) stand for
/// an app that Navalia already shows, on its bar, its shelf or in the list.
pub(crate) struct KnownApps {
    tips: Vec<String>,
    programs: std::collections::HashSet<String>,
    scripts: Vec<String>,
    /// Icons that cannot be clicked here, but know their app and its picture.
    silent: Vec<TrayIcon>,
}

impl KnownApps {
    fn new(host: Vec<TrayIcon>, shelf: &[ShelfItem]) -> Self {
        let (active, silent): (Vec<_>, Vec<_>) =
            host.into_iter().partition(|icon| icon.callback != 0);
        Self {
            tips: active.iter().map(|icon| icon.tip.clone()).collect(),
            programs: shelf
                .iter()
                .filter_map(|item| item.program.clone())
                .chain(["navalia.exe".to_owned(), "explorer.exe".to_owned()])
                .filter(|program| !program.is_empty())
                .collect(),
            scripts: shelf.iter().filter_map(ShelfItem::script).collect(),
            silent,
        }
    }

    /// These programs' icons are on the bar too.
    fn and_programs(mut self, programs: impl Iterator<Item = String>) -> Self {
        self.programs.extend(programs);
        self
    }

    /// The icon with its label, or `None` when its app is already shown.
    pub(crate) fn admit(&self, mut icon: OverflowIcon) -> Option<(String, OverflowIcon)> {
        let name = one_line(&icon.name);
        let silent = self.silent.iter().find(|silent| {
            let tip = one_line(&silent.tip);
            !tip.is_empty() && name.contains(&tip)
        });
        if let Some(silent) = silent {
            icon.programs = vec![silent.program.clone()];
            icon.pid = silent.owner_pid;
            if let Some(image) = &silent.image {
                icon.image = Some(image.as_ref().clone());
            }
        }
        let known = name.is_empty()
            || name == "Navalia"
            || self.tips.iter().any(|tip| same_tip(tip, &icon.name))
            || self
                .scripts
                .iter()
                .any(|script| names_script(&icon.name, script))
            || icon
                .programs
                .iter()
                .any(|program| self.programs.contains(program));
        let label = silent.map_or_else(|| overflow_label(&icon.name), TrayIcon::display_name);
        (!known).then_some((label, icon))
    }
}

/// Network, volume and taskbar buttons, read only when Windows reports a change.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Status {
    bluetooth_on: bool,
    network: Network,
    volume: Option<Volume>,
    buttons: TaskbarButtons,
    privacy: Privacy,
    battery_percentage: bool,
}

/// Full-width taskbar backdrop configuration when auto-hide is off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskbarBackdrop {
    pub style: navalia_config::TaskbarStyle,
    pub color: Option<(u8, u8, u8)>,
    pub height: i32,
    pub below_hwnd: isize,
    /// Drawn clear only while the desktop is empty (`taskbar_clear_on_desktop`):
    /// the bar keeps the height of its chosen style, so its icons stay put.
    pub cleared: bool,
}

/// What the bar was last drawn for.
#[derive(Clone, PartialEq)]
struct Look {
    accessories: [Option<AccessoryReading>; 2],
    /// The system monitor's lines (see `MenuBar::monitor_lines`) while on.
    monitor: Option<[String; 4]>,
    language: Language,
    screen: RECT,
    scale: f32,
    /// Horizontal screen X range reserved for the centered bottom dock (`------- XXX ----------`).
    dock_cutout: Option<(i32, i32)>,
    taskbar_backdrop: TaskbarBackdrop,
    /// The theme's material; `light` and `glass` are its other two halves
    /// (see `appearance::Look`).
    material: Material,
    light: bool,
    /// See `system::transparency_enabled`.
    glass: bool,
    clock: String,
    /// The input language indicator, when more than one is installed.
    input: Option<String>,
    battery: Option<Battery>,
    status: Status,
    widgets: MenuBarWidgets,
    usage: Snapshot,
    usage_enabled: bool,
    usage_position: AiUsagePosition,
    usage_interval_minutes: u32,
    usage_only_running: bool,
    active_providers: ActiveProviders,
    panel: Option<Island>,
    usage_refreshing: bool,
    tray_items: Vec<TrayIcon>,
    /// `Config::menu_bar_hidden_items`.
    hidden: Vec<String>,
    shelf: Vec<ShelfItem>,
    /// Per shelf item, the live tray icon of the program it runs. That icon
    /// leaves `tray_items`, so the app shows once, on the shelf.
    shelf_tray: Vec<Option<TrayIcon>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AccessoryReading {
    kind: AccessoryKind,
    percent: Option<u8>,
}

// Compare only visible readings: unrelated names/devices do not redraw the bar.
fn accessory_readings(snapshot: &AccessorySnapshot) -> [Option<AccessoryReading>; 2] {
    snapshot.compact().map(|device| {
        device.map(|device| AccessoryReading {
            kind: device.kind,
            percent: device.percent,
        })
    })
}

impl Look {
    pub(super) fn panel_content_height(&self) -> f32 {
        match self.panel {
            Some(Island::Volume) => 184.0,
            Some(Island::Usage) => {
                74.0 + Provider::ALL
                    .into_iter()
                    .filter(|provider| self.active_providers.has(*provider))
                    .map(|provider| usage_row_height(self.usage.get(provider)))
                    .sum::<f32>()
            }
            None => 0.0,
        }
    }

    pub(super) fn panel_height(&self) -> f32 {
        let natural = self.panel_content_height();
        if self.panel == Some(Island::Usage) {
            let available = (self.screen.bottom - self.screen.top) as f32 / self.scale
                - HEIGHT
                - PANEL_GAP
                - PANEL_SHADOW_MARGIN;
            natural.min(available.max(0.0))
        } else {
            natural
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Island {
    Usage,
    Volume,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Span {
    left: f32,
    right: f32,
}

impl Span {
    pub(super) fn width(self) -> f32 {
        self.right - self.left
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
struct VolumeTrack {
    center_x: f32,
    top: f32,
    bottom: f32,
}

#[derive(Clone, Copy)]
enum IslandAction {
    Toggle(Island),
    Volume(VolumeTrack),
    Mute,
    Refresh,
    SignIn(Provider),
    ScrollUsage(i8),
}

#[derive(Clone, Copy)]
struct IslandHit {
    bounds: (f32, f32, f32, f32),
    action: IslandAction,
}

/// A retained, clipped body. Wheel/arrow input only changes its transform and
/// arrow opacity; no quota queries or redraws.
struct UsageViewport {
    content: ContainerVisual,
    maximum: f32,
    scale: f32,
    bounds: (f32, f32, f32, f32),
    up: SpriteVisual,
    down: SpriteVisual,
}

impl IslandHit {
    pub(super) fn at(&self, x: f32, y: f32) -> bool {
        let (left, top, right, bottom) = self.bounds;
        x >= left && x < right && y >= top && y < bottom
    }
}

struct ExitAnimation {
    batch: CompositionScopedBatch,
    completed: i64,
}

/// Only these retained visuals move during a volume gesture. The rest of the menu bar keep their existing visual tree.
struct VolumeControls {
    fill: CompositionRoundedRectangleGeometry,
    value: SpriteVisual,
    geometry: IslandGeometry,
    track_width: f32,
    height: f32,
    position_percent: Option<u8>,
    label_percent: u8,
}

impl VolumeControls {
    pub(super) fn move_to(&mut self, percent: u8) -> Result<()> {
        if self.position_percent == Some(percent) {
            return Ok(());
        }
        let radius = self.track_width / 2.0;
        let filled = self.height * f32::from(percent) / 100.0;
        self.fill.SetSize(Vector2::new(self.track_width, filled))?;
        self.fill
            .SetOffset(Vector2::new(0.0, self.height - filled))?;
        self.fill
            .SetCornerRadius(Vector2::new(radius, radius.min(filled / 2.0)))?;
        self.position_percent = Some(percent);
        Ok(())
    }

    pub(super) fn paint(&mut self, gfx: &Gfx, percent: u8) -> Result<()> {
        self.move_to(percent)?;
        if self.label_percent != percent {
            let label = gfx.text_brush_sized(
                &format!("{percent}%"),
                self.geometry.scale,
                10.5,
                false,
                self.geometry.ink(),
            )?;
            self.value
                .SetBrush(&label.brush.cast::<CompositionBrush>()?)?;
            self.value
                .SetSize(Vector2::new(label.width, label.height))?;
            self.value.SetOffset(Vector3::new(
                (self.geometry.width - label.width) / 2.0,
                self.geometry.px(12.0),
                0.0,
            ))?;
            self.label_percent = percent;
        }
        Ok(())
    }
}

impl Drop for ExitAnimation {
    fn drop(&mut self) {
        let _ = self.batch.RemoveCompleted(self.completed);
    }
}

pub struct MenuBar {
    bluetooth: Option<bluetooth::Monitor>,
    accessories: Option<accessories::Monitor>,
    accessories_enabled: bool,
    accessory_retry_at: Instant,
    /// The system monitor's counters, only while it samples (issue #64).
    monitor: Option<navalia_shell::monitor::Sampler>,
    monitor_reading: navalia_shell::monitor::Reading,
    /// Widest each monitor column has been at this scale: digits changing
    /// width must not shift the rest of the bar every two seconds.
    monitor_widths: (f32, [f32; 2]),
    hwnd: HWND,
    _target: DesktopWindowTarget,
    /// The bar window's root: moves the layout so the bar row sits at its top.
    frame: ContainerVisual,
    /// Stable parent: content refreshes must not restart reveal animations.
    surface: ContainerVisual,
    /// The open panel's own window, its composition root, and where it goes
    /// on screen (`None` while no panel is open).
    panel_hwnd: HWND,
    _panel_target: DesktopWindowTarget,
    panel_root: ContainerVisual,
    panel_window: Option<RECT>,
    appbar: Option<AppBar>,
    look: Option<Look>,
    dirty: bool,
    defer_hidden_builds: bool,
    batch_updates: bool,
    session_locked: bool,
    /// Clickable spans, in window pixels.
    zones: Vec<(f32, f32, Action)>,
    visible: bool,
    /// Whether the bar hides now, until the pointer reaches the top edge:
    /// always with "Automatically hide", and with "Intelligent" while the
    /// window in front reaches under it (`covered`).
    auto_hide: bool,
    /// The user's choice of hiding (`Config::menu_bar_auto_hide`).
    hide_setting: bool,
    /// Intelligent hiding (`Config::menu_bar_smart_hide`, issue #61): like
    /// the dock's, the bar hides only while the window in front reaches
    /// under it. It reserves no strip of the screen then, or each switch
    /// would resize every maximized window.
    smart: bool,
    /// The window in front reaches under the bar (see `set_covered`).
    covered: bool,
    /// With auto-hide on: the pointer is at the top edge, so the bar shows.
    revealed: bool,
    hide_until: Option<Instant>,
    animation_epoch: usize,
    exit_animation: Option<ExitAnimation>,
    /// Where the full bar goes on screen.
    bounds: RECT,
    /// Horizontal screen X range occupied by the bottom dock (`------- XXX ----------`).
    dock_cutout: Option<(i32, i32)>,
    taskbar_backdrop: TaskbarBackdrop,
    status: Status,
    widgets: MenuBarWidgets,
    /// What the clock opens (`Config::menu_bar_clock_target`). Not drawn, so
    /// it lives outside `widgets` and changing it redraws nothing.
    clock_target: Option<String>,
    usage: Option<UsageMonitor>,
    usage_settings: AiUsageSettings,
    /// Where each provider sits in the closed island, as screen x.
    usage_anchors: Vec<(Provider, i32)>,
    /// A moment for the crab, waiting for the dock (see `take_cue`).
    cue: Option<(mascot::Act, i32)>,
    /// Whether the network was up at the last reading (`None` before the
    /// first), since when it is down, and whether that was told.
    online: Option<bool>,
    offline_since: Option<Instant>,
    offline_told: bool,
    volume_drag: Option<VolumeTrack>,
    pending_volume: Option<u8>,
    volume_target: Option<u8>,
    volume_controls: Option<VolumeControls>,
    clock_timer: bool,
    usage_scroll: f32,
    usage_viewport: Option<UsageViewport>,
    suppress_volume_release: bool,
    panel: Option<Island>,
    visual_height: i32,
    triggers_span: Span,
    usage_trigger_span: Span,
    sound_trigger_span: Span,
    panel_span: Span,
    island_hits: Vec<IslandHit>,
    outside_click_hook: Option<HHOOK>,
    /// Held for their callbacks; dropping them unsubscribes.
    _network: Option<NetworkWatch>,
    /// Hears when apps start or stop using the microphone or camera.
    privacy_watch: Option<status::PrivacyWatch>,
    /// Windows' taskbar preferences, including the battery percentage.
    settings_watch: Option<RegistryWatch>,
    /// Search uses its own Windows preference key.
    search_watch: Option<RegistryWatch>,
    audio: Option<AudioWatch>,
    /// Other apps' notification-area icons, received while the bar lives.
    tray_host: Option<TrayHost>,
    tray_items: Vec<TrayIcon>,
    /// The icons only Explorer knows that the user placed on the bar.
    explorers_items: Vec<TrayIcon>,
    explorers_read: Option<Instant>,
    tray_order: Vec<String>,
    tray_press: Option<(IconKey, f32, f32)>,
    tray_press_icon: Option<TrayIcon>,
    /// The icon being dragged, when it comes from the arrow's list.
    tray_pulled: Option<TrayIcon>,
    tray_dragging: bool,
    tray_marker: Option<ShapeVisual>,
    tray_drag_preview: Option<TrayDragPreview>,
    ignore_tray_release: bool,
    /// Drawn pictures by icon id, with the picture's serial.
    tray_icons: HashMap<String, (u64, Option<CompositionSurfaceBrush>)>,
    /// The last tray click, to tell a double click.
    tray_last_click: Option<(IconKey, Instant)>,
    /// Icons the user hid (`Config::menu_bar_hidden_items`).
    hidden: Vec<String>,
    /// `Config::menu_bar_shelf`, with each entry's icon.
    shelf: Vec<ShelfItem>,
    /// Drawn shelf icons by path, with the side and live tray serial they were drawn at.
    shelf_brushes: HashMap<String, (u32, u64, CompositionSurfaceBrush)>,
    /// Static status glyphs and bar icons cached across rebuilds.
    static_brushes: HashMap<StaticBrushKey, LabelBrush>,
    /// AI provider logo brushes keyed by `(provider, dark_tint, icon_px)`.
    logo_brushes: HashMap<(Provider, bool, u32), CompositionBrush>,
    /// Retained visuals for 1Hz system monitor updates without full bar rebuilds.
    monitor_slot: Option<MonitorSlot>,
    /// Retained visual for minute clock updates when width stays constant.
    clock_slot: Option<ClockSlot>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) enum StaticBrushKey {
    Glyph {
        glyph: u32,
        scale_tenths: u32,
        dark_ink: bool,
    },
    ControlCenter {
        scale_tenths: u32,
        dark_ink: bool,
    },
    Wifi {
        bars: u8,
        has_internet: bool,
        scale_tenths: u32,
        dark_ink: bool,
    },
    Battery {
        percent: u8,
        charging: bool,
        saver: bool,
        scale_tenths: u32,
        dark_ink: bool,
    },
}

pub(super) struct MonitorSlot {
    pub(super) visuals: [SpriteVisual; 4],
    pub(super) max_widths: [f32; 2],
    pub(super) right: f32,
    pub(super) bar_y: f32,
    pub(super) height: f32,
    pub(super) scale: f32,
    pub(super) dark_ink: bool,
}

pub(super) struct ClockSlot {
    pub(super) visual: SpriteVisual,
    pub(super) right: f32,
    pub(super) width: f32,
    pub(super) bar_y: f32,
    pub(super) height: f32,
    pub(super) scale: f32,
    pub(super) dark_ink: bool,
}

unsafe extern "system" fn bar_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        // Let the popup take focus. Activating the full-width backdrop on
        // mouse-down can raise it over the dock before button-up opens the menu.
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_WINDOWPOSCHANGING => {
            // Windows can also raise the bar while restoring foreground focus.
            // Preserve the same stacking order as MenuBar::place and raise.
            // SAFETY: Windows supplies a writable WINDOWPOS for this message.
            let pos = unsafe { &mut *(l.0 as *mut WINDOWPOS) };
            if !pos.flags.contains(SWP_NOZORDER)
                && (pos.hwndInsertAfter == HWND_TOP || pos.hwndInsertAfter == HWND_TOPMOST)
            {
                // SAFETY: This window stores its dock visual handle in user data.
                let dock = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
                if dock != 0 && unsafe { IsWindow(Some(HWND(dock as *mut _))).as_bool() } {
                    pos.hwndInsertAfter = HWND(dock as *mut _);
                }
            }
            return unsafe { DefWindowProcW(hwnd, msg, w, l) };
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONUP | WM_MOUSEMOVE | WM_MOUSELEAVE
        | WM_MOUSEWHEEL => {
            let offset = (0, BAR_WINDOW_Y.load(Ordering::Relaxed));
            // SAFETY: Forwarded from this window's own procedure.
            return unsafe { pointer_message(hwnd, msg, w, l, offset) };
        }
        WM_TIMER if w.0 == POINTER_TIMER => app::menu_bar_check_pointer(),
        WM_TIMER if w.0 == TRAY_DRAG_TIMER => app::menu_bar_tray_tick(),
        WM_TIMER if w.0 == VOLUME_TIMER => app::menu_bar_volume_flush(),
        WM_TIMER if w.0 == MONITOR_TIMER => app::menu_bar_monitor_tick(),
        WM_TIMER if w.0 == INPUT_LANG_TIMER => app::menu_bar_refresh_input(),
        WM_CAPTURECHANGED => {
            // Avoid reentering the app borrow inside Set/ReleaseCapture.
            unsafe {
                let _ = PostMessageW(Some(hwnd), VOLUME_CAPTURE_LOST, WPARAM(0), LPARAM(0));
            }
        }
        VOLUME_CAPTURE_LOST => {
            // A delayed notification must not cancel a newer drag.
            if unsafe { GetCapture() } != hwnd {
                app::menu_bar_volume_release(None);
            }
        }
        WM_TIMER if w.0 == HIDE_ANIMATION_TIMER => app::menu_bar_finish_hide(None),
        HIDE_ANIMATION_DONE => app::menu_bar_finish_hide(Some(w.0)),
        DISMISS_ISLAND => app::menu_bar_dismiss_island(),
        REGISTRY_CHANGED => app::menu_bar_registry_changed(),
        ACCESSORIES_CHANGED => app::menu_bar_accessories_changed(),
        BLUETOOTH_CHANGED => app::menu_bar_bluetooth_changed(),
        TRAY_ICONS_CHANGED => app::menu_bar_tray_changed(),
        AUDIO_CHANGED => {
            if !AUDIO_TICK_PENDING.swap(true, Ordering::Relaxed) {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), AUDIO_TICK, WPARAM(0), LPARAM(0));
                }
            }
        }
        AUDIO_TICK => {
            AUDIO_TICK_PENDING.store(false, Ordering::Relaxed);
            app::menu_bar_audio_changed();
        }
        WM_SETCURSOR => {
            use windows::Win32::UI::WindowsAndMessaging::IDC_SIZEALL;
            let cursor_id = if TRAY_DRAGGING.load(Ordering::Relaxed) {
                IDC_SIZEALL
            } else {
                IDC_ARROW
            };
            // SAFETY: Keep the drag cursor during tray reorder and the standard arrow otherwise.
            if let Ok(cursor) = unsafe { LoadCursorW(None, cursor_id) } {
                unsafe { SetCursor(Some(cursor)) };
                return LRESULT(1);
            }
            return unsafe { DefWindowProcW(hwnd, msg, w, l) };
        }
        WM_NCHITTEST => {
            let x = (l.0 & 0xFFFF) as i16 as i32;
            let y = (l.0 >> 16) as i16 as i32;
            let bar_top = BAR_TOP.load(Ordering::Relaxed);
            if y < bar_top {
                if y < PANEL_TOP.load(Ordering::Relaxed)
                    || x < PANEL_LEFT.load(Ordering::Relaxed)
                    || x >= PANEL_RIGHT.load(Ordering::Relaxed)
                {
                    return LRESULT(-1);
                }
            } else {
                let dock_left = DOCK_LEFT.load(Ordering::Relaxed);
                let dock_right = DOCK_RIGHT.load(Ordering::Relaxed);
                if dock_right > dock_left && x >= dock_left && x < dock_right {
                    return LRESULT(-1);
                }
            }
            // SAFETY: Default hit testing for the bar wings and the upward island popup.
            return unsafe { DefWindowProcW(hwnd, msg, w, l) };
        }
        // The minute changed, the charger was plugged or unplugged, the
        // network or volume changed, or a Windows setting (taskbar buttons).
        // Nothing the bar shows depends on the work area.
        WM_SETTINGCHANGE if w.0 == SPI_SETWORKAREA => {}
        // Some of these are sent while the dock is busy reserving space, and
        // updating then was dropped. From the message loop the dock is never
        // busy, and a burst of them makes a single update.
        // WM_TIMECHANGE: the clock or time zone was changed.
        WM_TIMER | WM_POWERBROADCAST | WM_TIMECHANGE | STATUS_CHANGED | USAGE_CHANGED
        | WM_SETTINGCHANGE => {
            if msg == WM_POWERBROADCAST && matches!(w.0, 7 | 18) {
                app::menu_bar_accessories_reset();
            }
            if msg == WM_POWERBROADCAST && w.0 == PBT_POWERSETTINGCHANGE as usize {
                // SAFETY: Windows owns the setting payload for this message.
                unsafe {
                    navalia_shell::power::power_setting_changed(l);
                }
            }
            if !TICK_PENDING.swap(true, Ordering::Relaxed) {
                // SAFETY: Posting to our own live window.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), TICK, WPARAM(0), LPARAM(0));
                }
            }
        }
        TICK => {
            TICK_PENDING.store(false, Ordering::Relaxed);
            app::menu_bar_tick();
        }
        // SAFETY: Standard forwarding of unhandled messages.
        _ => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
    LRESULT(0)
}

/// Mouse input for the bar and its panel window, with client coordinates
/// moved by `offset` into the bar's layout space (see `BAR_WINDOW_Y`).
///
/// # Safety
/// Call only from the window procedure of `hwnd`, with its message.
unsafe fn pointer_message(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    offset: (i32, i32),
) -> LRESULT {
    let x = f32::from((l.0 & 0xFFFF) as i16) + offset.0 as f32;
    let y = f32::from((l.0 >> 16) as i16) + offset.1 as f32;
    match msg {
        WM_LBUTTONDOWN => {
            launcher::note_menu_bar_press();
            app::menu_bar_pressed(x, y);
        }
        WM_LBUTTONUP => {
            if !app::menu_bar_tray_release((x, y), false) && !app::menu_bar_volume_release(Some(y))
            {
                app::menu_bar_clicked(x, y);
            }
        }
        WM_RBUTTONUP => {
            let shift = w.0 & windows::Win32::System::SystemServices::MK_SHIFT.0 as usize != 0;
            if !app::menu_bar_right_clicked(x, y, shift) {
                // SAFETY: Standard forwarding of an unhandled message.
                return unsafe { DefWindowProcW(hwnd, msg, w, l) };
            }
        }
        WM_MOUSEMOVE => app::menu_bar_pointer_moved(x, y),
        WM_MOUSELEAVE => app::menu_bar_check_pointer(),
        WM_MOUSEWHEEL => {
            let delta = (w.0 >> 16) as u16 as i16;
            // Wheel messages carry screen coordinates.
            let point = POINT {
                x: (l.0 & 0xFFFF) as i16 as i32,
                y: (l.0 >> 16) as i16 as i32,
            };
            if !app::menu_bar_scrolled(point, delta) {
                // SAFETY: Standard forwarding of an unhandled message.
                return unsafe { DefWindowProcW(hwnd, msg, w, l) };
            }
        }
        // SAFETY: Standard forwarding of unhandled messages.
        _ => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
    LRESULT(0)
}

/// The window an open panel (AI usage, volume) is shown in: just
/// the panel and its shadow, never the width of the screen.
unsafe extern "system" fn panel_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONUP | WM_MOUSEMOVE | WM_MOUSELEAVE
        | WM_MOUSEWHEEL => {
            let offset = (
                PANEL_WINDOW_X.load(Ordering::Relaxed),
                PANEL_WINDOW_Y.load(Ordering::Relaxed),
            );
            // SAFETY: Forwarded from this window's own procedure.
            unsafe { pointer_message(hwnd, msg, w, l, offset) }
        }
        WM_SETCURSOR => {
            // SAFETY: The standard arrow over the panel.
            if let Ok(cursor) = unsafe { LoadCursorW(None, IDC_ARROW) } {
                unsafe { SetCursor(Some(cursor)) };
                return LRESULT(1);
            }
            // SAFETY: Standard forwarding of an unhandled message.
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_NCHITTEST => {
            // Only the panel takes the pointer; its shadow passes it on to
            // the bar beneath, on this thread too.
            let x = (l.0 & 0xFFFF) as i16 as i32;
            let y = (l.0 >> 16) as i16 as i32;
            if y < PANEL_TOP.load(Ordering::Relaxed)
                || y >= PANEL_BOTTOM.load(Ordering::Relaxed)
                || x < PANEL_LEFT.load(Ordering::Relaxed)
                || x >= PANEL_RIGHT.load(Ordering::Relaxed)
            {
                return LRESULT(-1);
            }
            // SAFETY: Standard hit testing inside the panel.
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        // SAFETY: Standard forwarding of unhandled messages.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

unsafe extern "system" fn outside_click_proc(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0
        && matches!(
            w.0 as u32,
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
        )
    {
        // SAFETY: Windows provides an MSLLHOOKSTRUCT for mouse hook actions.
        let point = unsafe { (*(l.0 as *const MSLLHOOKSTRUCT)).pt };
        let in_triggers = point.y >= BAR_TOP.load(Ordering::Relaxed)
            && point.y < BAR_BOTTOM.load(Ordering::Relaxed)
            && point.x >= TRIGGERS_LEFT.load(Ordering::Relaxed)
            && point.x < TRIGGERS_RIGHT.load(Ordering::Relaxed);
        let in_panel = point.y >= PANEL_TOP.load(Ordering::Relaxed)
            && point.y < PANEL_BOTTOM.load(Ordering::Relaxed)
            && point.x >= PANEL_LEFT.load(Ordering::Relaxed)
            && point.x < PANEL_RIGHT.load(Ordering::Relaxed);
        if !in_triggers && !in_panel {
            let window = ISLAND_HOOK_WINDOW.load(Ordering::Relaxed);
            if window != 0 {
                // SAFETY: The window remains live until the hook is removed in Drop.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(window as *mut _)),
                        DISMISS_ISLAND,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
    }
    // SAFETY: Never consume the click; the target application must receive it.
    unsafe { CallNextHookEx(None, code, w, l) }
}

mod draw;
mod input;
mod layout;
mod state;
use draw::*;
use layout::*;
#[cfg(test)]
use state::same_volume_indicator;
#[cfg(test)]
mod tests;

impl MenuBar {
    pub fn create(
        gfx: &Gfx,
        usage_enabled: bool,
        auto_hide: bool,
        widgets: MenuBarWidgets,
    ) -> Result<Self> {
        let class = w!("NavaliaMenuBar");
        // SAFETY: Standard class registration and window creation on the UI
        // thread; the window is destroyed in `Drop`.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None)?;
            // Registering an existing class fails harmlessly.
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(bar_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: class,
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class,
                w!("Navalia"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            // Without this, the system backdrop brush appears black.
            let enable = BOOL::from(true);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_HOSTBACKDROPBRUSH,
                (&raw const enable).cast(),
                size_of::<BOOL>() as u32,
            );
            hwnd
        };
        let target = unsafe {
            // SAFETY: `hwnd` is the live window created above.
            gfx.compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(hwnd, true)?
        };
        // Our compositor owns the transition; do not combine it with DWM's
        // native show/hide effect, which can present a cached opaque frame.
        system::set_window_transitions(hwnd.0 as isize, false);
        let frame = gfx.compositor.CreateContainerVisual()?;
        let surface = gfx.compositor.CreateContainerVisual()?;
        frame.Children()?.InsertAtTop(&surface)?;
        target.SetRoot(&frame)?;
        let panel_class = w!("NavaliaMenuBarPanel");
        // SAFETY: As for the bar's window above; destroyed in `Drop`.
        let panel_hwnd = unsafe {
            let instance = GetModuleHandleW(None)?;
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(panel_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: panel_class,
                ..Default::default()
            });
            let panel_hwnd = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                panel_class,
                w!("Navalia"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            // The panel is glass: what is behind it shows through.
            let enable = BOOL::from(true);
            let _ = DwmSetWindowAttribute(
                panel_hwnd,
                DWMWA_USE_HOSTBACKDROPBRUSH,
                (&raw const enable).cast(),
                size_of::<BOOL>() as u32,
            );
            panel_hwnd
        };
        // SAFETY: `panel_hwnd` is the live window created above.
        let panel_target = unsafe {
            gfx.compositor
                .cast::<ICompositorDesktopInterop>()?
                .CreateDesktopWindowTarget(panel_hwnd, true)?
        };
        system::set_window_transitions(panel_hwnd.0 as isize, false);
        let panel_root = gfx.compositor.CreateContainerVisual()?;
        panel_target.SetRoot(&panel_root)?;
        let mut bar = Self {
            accessories: None,
            accessories_enabled: false,
            accessory_retry_at: Instant::now() + Duration::from_secs(60),
            monitor: None,
            monitor_reading: navalia_shell::monitor::Reading::default(),
            monitor_widths: (0.0, [0.0; 2]),
            hwnd,
            _target: target,
            frame,
            surface,
            panel_hwnd,
            _panel_target: panel_target,
            panel_root,
            panel_window: None,
            appbar: None,
            look: None,
            dirty: false,
            defer_hidden_builds: false,
            batch_updates: false,
            session_locked: false,
            zones: Vec::new(),
            visible: true,
            auto_hide,
            hide_setting: auto_hide,
            smart: false,
            covered: false,
            revealed: false,
            hide_until: None,
            animation_epoch: 0,
            exit_animation: None,
            bounds: RECT::default(),
            dock_cutout: None,
            taskbar_backdrop: TaskbarBackdrop::default(),
            status: Status {
                bluetooth_on: false,
                network: Network::Offline,
                volume: None,
                buttons: TaskbarButtons::default(),
                privacy: Privacy::default(),
                battery_percentage: false,
            },
            widgets,
            clock_target: None,
            usage: usage_enabled.then(|| UsageMonitor::new(hwnd.0 as isize, USAGE_CHANGED)),
            usage_settings: AiUsageSettings::default(),
            usage_anchors: Vec::new(),
            cue: None,
            online: None,
            offline_since: None,
            offline_told: false,
            volume_drag: None,
            pending_volume: None,
            volume_target: None,
            volume_controls: None,
            clock_timer: false,
            usage_scroll: 0.0,
            usage_viewport: None,
            suppress_volume_release: false,
            panel: None,
            visual_height: 0,
            triggers_span: Span::default(),
            usage_trigger_span: Span::default(),
            sound_trigger_span: Span::default(),
            panel_span: Span::default(),
            island_hits: Vec::new(),
            outside_click_hook: None,
            bluetooth: bluetooth::Monitor::new(hwnd.0 as isize, BLUETOOTH_CHANGED).ok(),
            _network: NetworkWatch::new(hwnd.0 as isize, STATUS_CHANGED),
            privacy_watch: status::watch_privacy(hwnd.0 as isize, REGISTRY_CHANGED),
            settings_watch: status::watch_taskbar_settings(hwnd.0 as isize, REGISTRY_CHANGED),
            search_watch: status::watch_search_settings(hwnd.0 as isize, REGISTRY_CHANGED),
            audio: AudioWatch::new(hwnd.0 as isize, AUDIO_CHANGED),
            tray_host: TrayHost::start(hwnd.0 as isize, TRAY_ICONS_CHANGED),
            tray_items: Vec::new(),
            explorers_items: Vec::new(),
            explorers_read: None,
            tray_icons: HashMap::new(),
            tray_last_click: None,
            tray_order: Vec::new(),
            tray_press: None,
            tray_press_icon: None,
            tray_pulled: None,
            tray_dragging: false,
            tray_marker: None,
            tray_drag_preview: None,
            ignore_tray_release: false,
            hidden: Vec::new(),
            shelf: Vec::new(),
            shelf_brushes: HashMap::new(),
            static_brushes: HashMap::new(),
            logo_brushes: HashMap::new(),
            monitor_slot: None,
            clock_slot: None,
        };
        AUDIO_TICK_PENDING.store(false, Ordering::Relaxed);
        bar.update_status();
        bar.refresh(gfx)?;
        bar.schedule_next_minute();
        Ok(bar)
    }

    pub fn set_dock_cutout(&mut self, gfx: &Gfx, cutout: Option<(i32, i32)>) -> Result<()> {
        if self.dock_cutout == cutout {
            return Ok(());
        }
        self.dock_cutout = cutout;
        self.refresh(gfx)
    }

    pub fn set_taskbar_backdrop(&mut self, gfx: &Gfx, backdrop: TaskbarBackdrop) -> Result<()> {
        if self.taskbar_backdrop == backdrop {
            return Ok(());
        }
        // SAFETY: This is our live bar window and the value is a handle, never dereferenced.
        unsafe { SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, backdrop.below_hwnd) };
        self.taskbar_backdrop = backdrop;
        self.refresh(gfx)
    }

    /// Hidden while an app is full screen.
    /// How tall the bar is at `scale`: the strip it keeps at the top of the
    /// primary display unless it hides itself. A side dock starts below it.
    #[allow(dead_code)]
    pub fn strip_height(scale: f32) -> i32 {
        (HEIGHT * scale).round() as i32
    }

    pub fn set_visible(&mut self, visible: bool) -> Result<()> {
        if !visible {
            self.release_volume(None)?;
        }
        if self.visible == visible {
            return Ok(());
        }
        self.visible = visible;
        if !visible && self.auto_hide {
            self.revealed = false;
        }
        self.place()
    }

    pub fn set_auto_hide(&mut self, auto_hide: bool) -> Result<()> {
        if self.hide_setting == auto_hide {
            return Ok(());
        }
        self.hide_setting = auto_hide;
        self.apply_hiding()
    }

    /// Intelligent hiding on or off (see `smart`).
    pub fn set_smart_hide(&mut self, smart: bool) -> Result<()> {
        if self.smart == smart {
            return Ok(());
        }
        self.smart = smart;
        self.apply_hiding()
    }

    /// A change of setting applies at once, without animation.
    pub(super) fn apply_hiding(&mut self) -> Result<()> {
        self.auto_hide = self.hide_setting || (self.smart && self.covered);
        self.revealed = false;
        self.hide_until = None;
        // The reserved strip may change even when hiding does not.
        self.place()
    }

    /// Whether the bar keeps a strip of the screen for itself, so windows
    /// are maximized below it: only while it neither auto-hides nor hides
    /// intelligently.
    #[allow(dead_code)]
    pub(super) fn reserves(&self) -> bool {
        !self.hide_setting && !self.smart
    }

    /// Where the bar is on screen, shown or not.
    pub fn bounds(&self) -> RECT {
        self.bounds
    }

    /// Intelligent hiding: whether the window in front reaches under the
    /// bar. It slides away as when the pointer leaves an auto-hiding bar,
    /// unless the pointer is on it, and slides back once nothing covers it;
    /// meanwhile the top edge reveals it as usual.
    pub fn set_usage_settings(
        &mut self,
        gfx: &Gfx,
        enabled: bool,
        settings: AiUsageSettings,
    ) -> Result<()> {
        let was_enabled = self.usage.is_some();
        if was_enabled == enabled && self.usage_settings == settings {
            return Ok(());
        }
        self.usage_settings = settings;
        if was_enabled != enabled {
            self.usage = enabled.then(|| UsageMonitor::new(self.hwnd.0 as isize, USAGE_CHANGED));
        }
        if let Some(usage) = &mut self.usage {
            let secs = u64::from(self.usage_settings.interval_minutes.max(1)) * 60;
            usage.set_interval(Duration::from_secs(secs));
        }
        self.refresh(gfx)
    }

    pub(super) fn target_providers(&self) -> ActiveProviders {
        if self.usage.is_none() {
            return ActiveProviders::default();
        }
        let configured = ActiveProviders::from_config(&self.usage_settings.providers);
        if self.usage_settings.only_running {
            configured.intersect(usage::cached_active_providers())
        } else {
            configured
        }
    }

    pub fn set_accessories_enabled(&mut self, gfx: &Gfx, enabled: bool) -> Result<()> {
        if self.accessories_enabled == enabled {
            return Ok(());
        }
        self.accessories_enabled = enabled;
        if enabled {
            self.restart_accessories(gfx)
        } else {
            self.accessories = None;
            self.refresh(gfx)
        }
    }

    pub fn set_widgets(&mut self, gfx: &Gfx, widgets: MenuBarWidgets) -> Result<()> {
        if self.widgets == widgets {
            return Ok(());
        }
        self.widgets = widgets;
        self.refresh(gfx)
    }

    /// The icons the user hid (`Config::menu_bar_hidden_items`).
    pub fn set_hidden_items(&mut self, gfx: &Gfx, hidden: &[String]) -> Result<()> {
        if self.hidden == hidden {
            return Ok(());
        }
        self.hidden = hidden.to_vec();
        self.sync_monitor(self.shown());
        self.refresh(gfx)
    }

    pub fn set_tray_order(&mut self, gfx: &Gfx, order: &[String]) -> Result<()> {
        if self.tray_order == order {
            return Ok(());
        }
        self.tray_order = order.to_vec();
        self.refresh(gfx)
    }

    /// The user's shelf (`Config::menu_bar_shelf`), in order.
    pub fn set_shelf(&mut self, gfx: &Gfx, paths: &[String]) -> Result<()> {
        if self.shelf.len() == paths.len()
            && self
                .shelf
                .iter()
                .zip(paths)
                .all(|(item, path)| &item.path == path)
        {
            return Ok(());
        }
        let old = std::mem::take(&mut self.shelf);
        self.shelf = paths
            .iter()
            .map(|path| {
                old.iter()
                    .find(|item| &item.path == path)
                    .cloned()
                    .unwrap_or_else(|| ShelfItem {
                        path: path.clone(),
                        program: shelf_program(path),
                        icon: navalia_shell::icons::load_icon(path, SHELF_ICON_LOAD)
                            .inspect_err(|error| {
                                navalia_shell::log::line(&format!("shelf icon {path}: {error}"));
                            })
                            .ok()
                            .map(Arc::new),
                    })
            })
            .collect();
        self.shelf_brushes
            .retain(|path, _| self.shelf.iter().any(|item| &item.path == path));
        self.refresh(gfx)
    }

    /// The live tray icon a shelf entry stands in for, if its program has one.
    pub(super) fn shelf_tray_icon(&self, item: &ShelfItem) -> Option<&TrayIcon> {
        self.tray_items.iter().find(|icon| item.claims(icon))
    }

    pub(super) fn is_hidden(&self, key: &str) -> bool {
        self.hidden.iter().any(|item| item == key)
    }

    fn action_hidden(&self, action: Action) -> bool {
        action
            .preference_key()
            .is_some_and(|key| self.is_hidden(key))
    }

    /// What clicking the clock opens; `None` for the notification center.
    pub fn set_clock_target(&mut self, target: Option<&str>) {
        if self.clock_target.as_deref() != target {
            self.clock_target = target.map(str::to_owned);
        }
    }

    /// The pointer reached the top edge or left the bar.
    /// The bottom bar never reserves space via AppBar; the dock owns the bottom edge.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn reserved_strip(&self) -> Option<RECT> {
        None
    }

    /// A change of setting applies at once, without animation.
    /// Positions the window along the bottom of the primary display.
    pub(super) fn shown(&self) -> bool {
        !self.session_locked && self.visible && (!self.auto_hide || self.revealed)
    }

    /// Defers full visual rebuilds while applying multiple settings at once.
    pub fn begin_batch(&mut self) {
        self.batch_updates = true;
    }

    /// Ends settings batching and rebuilds once if anything changed.
    pub fn end_batch(&mut self, gfx: &Gfx) -> Result<()> {
        self.batch_updates = false;
        self.flush_if_dirty(gfx)
    }

    /// Rebuilds deferred updates when the bar becomes visible again.
    pub fn flush_if_dirty(&mut self, gfx: &Gfx) -> Result<()> {
        if self.dirty && (self.shown() || self.look.is_none()) {
            self.refresh(gfx)?;
        }
        Ok(())
    }

    pub fn set_defer_hidden_builds(&mut self, defer: bool) {
        self.defer_hidden_builds = defer;
    }

    pub fn set_session_locked(&mut self, gfx: &Gfx, locked: bool) -> Result<()> {
        if self.session_locked == locked {
            return Ok(());
        }
        self.session_locked = locked;
        if let Some(host) = &self.tray_host {
            host.set_paused(locked);
        }
        if locked {
            self.kill_clock_timer();
            self.sync_monitor(false);
            if let Some(monitor) = &self.accessories {
                monitor.set_visible(false);
            }
            return Ok(());
        }
        if let Some(monitor) = &self.accessories {
            monitor.set_visible(self.shown());
        }
        self.sync_monitor(self.shown());
        self.tick(gfx)
    }
}

impl Drop for MenuBar {
    fn drop(&mut self) {
        self.search_watch = None;
        self.settings_watch = None;
        self.privacy_watch = None;
        self.bluetooth = None;
        self.accessories = None;
        self.exit_animation = None;
        ISLAND_HOOK_WINDOW.store(0, Ordering::Relaxed);
        edge_watch::set_menu_bar(None);
        if let Some(hook) = self.outside_click_hook.take() {
            // SAFETY: Do not leave a callback pointing at a destroyed window.
            unsafe {
                let _ = UnhookWindowsHookEx(hook);
            }
        }
        // Give the reserved strip back before the window goes away.
        self.appbar = None;
        // SAFETY: Our own windows, destroyed once.
        unsafe {
            let _ = DestroyWindow(self.panel_hwnd);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
