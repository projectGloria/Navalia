//! The arrow's list of tray icons, and the menus apps open from their tray
//! icons, all drawn as Navalia's own menus.
//!
//! Reading Explorer's icons and waiting for an app's menu both take time, so
//! they run on their own threads and come back through `TRAY_READY`.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    sync::Mutex,
    thread,
    time::Duration,
};

use navalia_shell::{
    native_menu::{Item, NativeMenu, Watch},
    overflow::{self, OverflowIcon},
    quit::{Quit, Running},
    tray::{self, IconKey, TrayClick, TrayIcon},
};
use windows::Win32::{
    Foundation::{LPARAM, POINT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VIRTUAL_KEY, VK_ESCAPE, VK_SHIFT},
        WindowsAndMessaging::{GetCursorPos, PostMessageW},
    },
};

use crate::{
    gfx::Gfx,
    menu::{self, MenuIcon, MenuItem, Pick, Placement},
    menubar::KnownApps,
    strings::text,
};

use super::{
    App, Outside, TRAY_READY, events::menu_bar_refresh, lifecycle::main_window, with_app,
    with_app_then,
};

/// An app opens its menu at once, or a click opened something else.
const LEFT_CLICK_WAIT: Duration = Duration::from_millis(600);
/// A right click nearly always opens a menu; a busy app may need a moment.
const RIGHT_CLICK_WAIT: Duration = Duration::from_millis(1500);

/// What a thread prepared for the UI thread to show.
pub(crate) enum Ready {
    List {
        icons: Vec<(Entry, Option<Quit>)>,
        anchor: POINT,
    },
    Menu {
        menu: NativeMenu,
        anchor: POINT,
    },
    /// Explorer's icons that belong on the bar.
    Placed(Vec<TrayIcon>),
}

/// One row of the arrow's list.
pub(crate) enum Entry {
    /// An icon its app registered with Navalia too.
    Own(TrayIcon),
    /// An icon only Explorer knows, with its label.
    Explorers(String, OverflowIcon),
}

impl Entry {
    /// The icon to place on the bar, if it can be there.
    fn for_bar(&self) -> Option<TrayIcon> {
        match self {
            Self::Own(icon) => Some(icon.clone()),
            Self::Explorers(_, icon) => icon.for_bar(&[]),
        }
    }
}

const MAX_READY: usize = 64;
static READY: Mutex<VecDeque<Ready>> = Mutex::new(VecDeque::new());

fn ready() -> std::sync::MutexGuard<'static, VecDeque<Ready>> {
    READY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `owner` is the dock's window: only the UI thread knows it.
fn hand_over(owner: isize, item: Ready) {
    {
        let mut q = ready();
        while q.len() >= MAX_READY {
            if let Some(Ready::Menu { menu, .. }) = q.pop_front() {
                menu.cancel();
            }
        }
        q.push_back(item);
    }
    // SAFETY: A message without pointers to the dock's own window.
    unsafe {
        let _ = PostMessageW(
            Some(windows::Win32::Foundation::HWND(owner as *mut _)),
            TRAY_READY,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

fn spawn(name: &str, work: impl FnOnce() + Send + 'static) {
    if let Err(error) = thread::Builder::new().name(name.into()).spawn(work) {
        navalia_shell::log::line(&format!("{name}: {error}"));
    }
}

/// `TRAY_READY` arrived.
pub(super) fn show_ready() {
    let Some(item) = ready().pop_front() else {
        return;
    };
    let item = match item {
        Ready::Placed(icons) => {
            with_app("Explorer's tray icons", move |app| match &mut app.menubar {
                Some(bar) => bar.set_explorers_items(&app.gfx, icons),
                None => Ok(()),
            });
            return;
        }
        item => item,
    };
    with_app_then("tray menu", move |app| {
        if app.menu_open {
            // Another menu opened meanwhile; an app's own must not stay open
            // where nobody can see it.
            if let Ready::Menu { menu, .. } = item {
                menu.cancel();
            }
            return Ok(None);
        }
        Ok(Some(Outside::TrayReady {
            gfx: app.gfx.clone(),
            ready: item,
        }))
    });
}

/// Opens the arrow's list: `icons`, and those of Explorer's whose app is not
/// among the `known` ones.
pub(super) fn list_icons(icons: Vec<TrayIcon>, known: KnownApps, anchor: POINT) {
    static LISTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if LISTING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let owner = main_window().0 as isize;
    spawn("navalia-tray-list", move || {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                LISTING.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _reset = Reset;
        let others = overflow::list();
        let running = Running::now();
        let others = others
            .into_iter()
            .filter(|icon| !running.left_behind(icon))
            .filter_map(|icon| known.admit(icon))
            .map(|(label, icon)| {
                let quit = Quit::explorers(&icon, &running);
                (Entry::Explorers(label, icon), quit)
            });
        let icons = icons
            .into_iter()
            .map(|icon| {
                let quit = Quit::own(&icon);
                (Entry::Own(icon), quit)
            })
            .chain(others)
            .collect();
        hand_over(owner, Ready::List { icons, anchor });
    });
}

/// Reads Explorer's icons that have a place in the bar's `order`.
pub(crate) fn read_explorers_icons(known: KnownApps, order: Vec<String>) {
    static READING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if READING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let owner = main_window().0 as isize;
    spawn("navalia-tray-read", move || {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                READING.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _reset = Reset;
        let mut icons: Vec<TrayIcon> = Vec::new();
        let listed = overflow::list();
        let running = Running::now();
        for (_, icon) in listed
            .into_iter()
            .filter(|icon| !running.left_behind(icon))
            .filter_map(|icon| known.admit(icon))
        {
            if let Some(icon) = icon.for_bar(&order)
                && order.contains(&icon.preference_key())
                && !icons.iter().any(|other| other.key == icon.key)
            {
                icons.push(icon);
            }
        }
        hand_over(owner, Ready::Placed(icons));
    });
}

/// Clicks `icon` and shows the menu it opens, if any, from `anchor`. `false`
/// if its app is gone.
pub(crate) fn click_tray_icon(
    icon: &TrayIcon,
    click: TrayClick,
    pointer: (i32, i32),
    anchor: POINT,
    shelf_path: Option<&str>,
) -> bool {
    let right = matches!(click, TrayClick::Right);
    if !right && icon.program.eq_ignore_ascii_case("taskmgr.exe") {
        // The first press already restored the window. Avoid a second launch.
        if click != TrayClick::Double {
            open_task_manager();
        }
        return true;
    }
    if matches!(icon.key, IconKey::Explorers(_)) {
        click_explorers_icon(icon.tip.clone(), right, anchor, shelf_path);
        return true;
    }
    let wait = wait_for(right);
    let watch = (adopts_menus() && !matches!(click, TrayClick::Double | TrayClick::FullDouble))
        .then(|| Watch::start(Some(icon.owner_pid)));
    match tray::try_click(icon, click, pointer) {
        tray::ClickOutcome::Sent => {
            if let Some(watch) = watch {
                adopt(watch, wait, anchor);
            }
            true
        }
        tray::ClickOutcome::Blocked => {
            drop(watch);
            if !icon.tip.is_empty() {
                click_explorers_icon(icon.tip.clone(), right, anchor, shelf_path);
                true
            } else {
                false
            }
        }
        tray::ClickOutcome::Gone => false,
    }
}

fn open_task_manager() {
    // Task Manager accepts callback messages without restoring its window.
    // Use the same single-instance activation as the dock's Task Manager command.
    super::run_outside(Outside::Open("taskmgr.exe".into()));
}

#[test]
#[ignore = "Requires a running Task Manager in the background and brings it forward"]
fn task_manager_tray_click_activates_existing_process() -> anyhow::Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let active = || {
        let mut pid = 0;
        // SAFETY: Read only the current foreground process ID.
        unsafe {
            GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
        }
        pid
    };
    let host = tray::TrayHost::start(0, 0).ok_or_else(|| anyhow::anyhow!("no tray host"))?;
    let icon = (0..50)
        .find_map(|_| {
            thread::sleep(Duration::from_millis(100));
            host.icons()
                .into_iter()
                .find(|icon| icon.shown() && icon.program == "taskmgr.exe")
        })
        .ok_or_else(|| anyhow::anyhow!("no visible Task Manager icon"))?;
    assert_ne!(
        active(),
        icon.owner_pid,
        "Task Manager must start in the background"
    );
    assert!(click_tray_icon(
        &icon,
        TrayClick::Left,
        (0, 0),
        POINT::default(),
        None
    ));
    for _ in 0..50 {
        thread::sleep(Duration::from_millis(100));
        if active() == icon.owner_pid {
            return Ok(());
        }
    }
    anyhow::bail!("the original Task Manager process did not become foreground")
}

fn click_explorers_icon(name: String, right: bool, anchor: POINT, shelf_path: Option<&str>) {
    let fallback = shelf_path.map(str::to_owned);
    let watch = adopts_menus().then(|| Watch::start(None));
    spawn("navalia-tray-click", move || {
        let result = overflow::activate(&name, right);
        if result == overflow::ClickResult::Invoked {
            return;
        }
        navalia_shell::log::line(&format!("hidden icon click: {result:?}"));
        if !right
            && result == overflow::ClickResult::Missing
            && let Some(id) = fallback
            && crate::shell_work::dispatch(crate::shell_work::Action::Open { id }).is_ok()
        {
            return;
        }
        crate::shell_work::notify_not_started();
    });
    if let Some(watch) = watch {
        adopt(watch, wait_for(right), anchor);
    }
}

const fn wait_for(right: bool) -> Duration {
    if right {
        RIGHT_CLICK_WAIT
    } else {
        LEFT_CLICK_WAIT
    }
}

/// A screen reader must keep the app's own menu.
fn adopts_menus() -> bool {
    !menu::needs_native_menu()
}

fn adopt(watch: Watch, wait: Duration, anchor: POINT) {
    let owner = main_window().0 as isize;
    spawn("navalia-tray-menu", move || {
        if let Some(menu) = watch.take(wait) {
            hand_over(owner, Ready::Menu { menu, anchor });
        }
    });
}

fn key_down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: Reads the state of a key.
    unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
}

impl Ready {
    pub(super) fn show(self, gfx: &Gfx) {
        let dark = !crate::appearance::menu_bar_light();
        match self {
            Self::List { icons, anchor } => show_list(gfx, icons, anchor, dark),
            Self::Menu { menu, anchor } => show_app_menu(gfx, menu, anchor, dark),
            Self::Placed(_) => {}
        }
        menu_bar_refresh();
    }
}

/// Runs a menu with the dock held still under it.
fn while_open<T>(show: impl FnOnce() -> T) -> T {
    with_app("open tray menu", |app| {
        app.menu_open = true;
        Ok(())
    });
    let answer = show();
    with_app("close tray menu", App::after_menu);
    answer
}

/// Quits the app of the list's row `command`. Returns the rows to take out:
/// an app can have several icons.
fn quit_from_list(quits: &mut [Option<Quit>], command: u32) -> Vec<u32> {
    let Some(quit) = command
        .checked_sub(1)
        .and_then(|index| quits.get_mut(index as usize)?.take())
    else {
        return Vec::new();
    };
    let mut gone = vec![command];
    for (other, command) in quits.iter_mut().zip(1..) {
        if other.as_ref().is_some_and(|other| other.same_app(&quit)) {
            *other = None;
            gone.push(command);
        }
    }
    spawn("navalia-tray-quit", move || {
        if !quit.run() {
            crate::shell_work::notify_end_task_failed();
        }
    });
    gone
}

/// Shows the list, and does what was chosen in it.
fn show_list(gfx: &Gfx, icons: Vec<(Entry, Option<Quit>)>, anchor: POINT, dark: bool) {
    let (entries, mut quits): (Vec<_>, Vec<_>) = icons.into_iter().unzip();
    let Some((command, pick)) = pick_from_list(gfx, &entries, &mut quits, anchor, dark) else {
        return;
    };
    let Some(entry) = command
        .checked_sub(1)
        .and_then(|index| entries.get(index as usize))
    else {
        return;
    };
    act_on_entry(gfx, entry, pick, anchor, dark);
}

fn pick_from_list(
    gfx: &Gfx,
    icons: &[Entry],
    quits: &mut [Option<Quit>],
    anchor: POINT,
    dark: bool,
) -> Option<(u32, Pick)> {
    let mut items: Vec<_> = icons
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let (label, icon) = match entry {
                Entry::Own(icon) => (icon.display_name(), icon.image.as_deref().cloned()),
                Entry::Explorers(label, icon) => (label.clone(), icon.image.clone()),
            };
            MenuItem::Action {
                command: index as u32 + 1,
                label: label.replace('&', "&&"),
                checked: false,
                enabled: true,
                icon: Some(icon.map_or(MenuIcon::Glyph('\u{E73A}'), MenuIcon::Image)),
            }
        })
        .collect();
    if items.is_empty() {
        items.push(MenuItem::Action {
            command: 0,
            label: text().no_hidden_icons.to_owned(),
            checked: false,
            enabled: false,
            icon: None,
        });
    }
    let draggable = (1..)
        .zip(icons)
        .filter_map(|(command, entry)| entry.for_bar().map(|_| command))
        .collect();
    // Only wait for a second press when the owner can receive mouse messages.
    let double_clickable = (1..)
        .zip(icons)
        .filter_map(|(command, entry)| match entry {
            Entry::Own(icon) if !icon.program.eq_ignore_ascii_case("taskmgr.exe") => Some(command),
            _ => None,
        })
        .collect();
    let quittable: Vec<u32> = (1..)
        .zip(quits.iter())
        .filter_map(|(command, quit)| quit.as_ref().map(|_| command))
        .collect();
    while_open(|| {
        menu::show_picking(
            gfx,
            main_window(),
            &items,
            anchor,
            dark,
            Placement::Above,
            draggable,
            double_clickable,
            &quittable,
            &mut |command| quit_from_list(quits, command),
        )
    })
}

fn act_on_entry(gfx: &Gfx, entry: &Entry, pick: Pick, anchor: POINT, dark: bool) {
    if pick == Pick::Drag {
        if let Some(icon) = entry.for_bar() {
            with_app("drag tray icon", move |app| {
                if let Some(bar) = &mut app.menubar {
                    bar.pull_tray_icon(&app.gfx, icon);
                }
                Ok(())
            });
        }
        return;
    }
    let right = pick == Pick::Right;
    let mut point = anchor;
    // SAFETY: The output points to a writable POINT.
    let _ = unsafe { GetCursorPos(&mut point) };
    let clicked = |icon: &TrayIcon, click| {
        if !click_tray_icon(icon, click, (point.x, point.y), anchor, None) {
            navalia_shell::log::line("tray icon click: its app is gone");
        }
    };
    match entry {
        Entry::Own(icon) if right && key_down(VK_SHIFT) => {
            let actions = [
                MenuItem::action(1, text().app_menu),
                MenuItem::action(2, text().show_on_menu_bar),
            ];
            let action = while_open(|| {
                menu::show(gfx, main_window(), &actions, anchor, dark, Placement::Above)
            });
            match action {
                Some(1) => clicked(icon, TrayClick::Right),
                Some(2) => {
                    let key = icon.preference_key();
                    with_app("show tray icon", move |app| app.show_tray_icon(key));
                }
                _ => {}
            }
        }
        Entry::Own(icon) if right => clicked(icon, TrayClick::Right),
        Entry::Own(icon) if pick == Pick::Double => clicked(icon, TrayClick::FullDouble),
        Entry::Own(icon) => clicked(icon, TrayClick::Left),
        Entry::Explorers(_, icon)
            if !right
                && icon
                    .programs
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case("taskmgr.exe")) =>
        {
            open_task_manager()
        }
        Entry::Explorers(_, icon) => click_explorers_icon(icon.name.clone(), right, anchor, None),
    }
}

/// Shows an app's menu, and the submenus opened from it, until something is
/// chosen or it closes.
fn show_app_menu(gfx: &Gfx, menu: NativeMenu, anchor: POINT, dark: bool) {
    let mut open = vec![menu];
    while let Some(current) = open.last() {
        let items = rows(&current.items);
        // The keyboard works in the app's own menu, and can open a submenu
        // there or leave it.
        let submenus = Watch::start(Some(current.pid()));
        let opened = RefCell::new(None);
        let gone = Cell::new(false);
        let poll = || {
            if !current.is_open() {
                gone.set(true);
                return None;
            }
            if let Some(submenu) = submenus.take(Duration::ZERO) {
                *opened.borrow_mut() = Some(submenu);
                return None;
            }
            (!key_down(VK_ESCAPE)).then(|| current.highlighted())
        };
        let chosen = while_open(|| {
            menu::show_for_other_app(
                gfx,
                main_window(),
                &items,
                anchor,
                dark,
                Placement::Above,
                &poll,
            )
        });
        let next = match chosen {
            Ok(Some(command)) => {
                let index = command.saturating_sub(1) as usize;
                let submenu = current.choose(index);
                if submenu.is_none() {
                    // A submenu that cannot be shown must not stay open unseen.
                    if current.is_submenu(index) {
                        current.cancel();
                    }
                    return;
                }
                submenu
            }
            Ok(None) => opened.into_inner(),
            Err(error) => {
                navalia_shell::log::line(&format!("tray menu: {error:#}"));
                None
            }
        };
        if let Some(submenu) = next {
            open.push(submenu);
        } else if gone.get() {
            // The keyboard went back from a submenu, or chose something and
            // the app is closing its menus one after another.
            open.retain(NativeMenu::is_open);
        } else {
            current.cancel();
            return;
        }
    }
}

fn rows(items: &[Item]) -> Vec<MenuItem> {
    items
        .iter()
        .enumerate()
        .map(|(index, item)| match item {
            Item::Separator => MenuItem::Separator,
            Item::Action {
                label,
                checked,
                enabled,
                submenu,
            } => MenuItem::Action {
                command: index as u32 + 1,
                label: if *submenu {
                    format!("{label}  \u{203A}")
                } else {
                    label.clone()
                },
                checked: *checked,
                enabled: *enabled,
                icon: None,
            },
        })
        .collect()
}
