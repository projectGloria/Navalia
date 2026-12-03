//! The classic Win32 menu another app opens from its tray icon, read and
//! operated from here so Navalia can draw it in its own colors.
//!
//! Windows has no way to recolor another program's menu. The menu stays open
//! in its app, moved off the screen, while Navalia shows its items; choosing
//! one there selects it in the real menu. Menus that apps draw themselves
//! (Electron, WPF) are not Win32 menus and are never touched, nor are those
//! of apps running as administrator, which Windows keeps out of reach.

use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::{
            Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN},
            WindowsAndMessaging::{
                FindWindowExW, GUITHREADINFO, GetGUIThreadInfo, GetMenuItemCount, GetMenuState,
                GetMenuStringW, GetWindowRect, GetWindowThreadProcessId, HMENU, IsWindow,
                IsWindowVisible, MF_BYPOSITION, MF_CHECKED, MF_DISABLED, MF_GRAYED, MF_HILITE,
                MF_POPUP, MF_SEPARATOR, MN_GETHMENU, PostMessageW, SMTO_ABORTIFHUNG,
                SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SendMessageTimeoutW, SetWindowPos,
                WM_CANCELMODE, WM_KEYDOWN,
            },
        },
    },
    core::w,
};

/// Selects an item by position; sent to the menu's window.
const MN_SELECTITEM: u32 = 0x01E5;
const ANSWER_TIMEOUT_MS: u32 = 300;
const POLL: Duration = Duration::from_millis(4);
/// Far outside any monitor layout.
const OFF_SCREEN: i32 = -32000;
const MAX_ITEMS: i32 = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Separator,
    Action {
        /// As the app wrote it, with its `&` marker.
        label: String,
        checked: bool,
        enabled: bool,
        submenu: bool,
    },
}

/// Waits for a menu that was not open when the watch began. Create it before
/// the click that opens the menu.
pub struct Watch {
    /// The menu's app; any but this one without it.
    pid: Option<u32>,
    known: Vec<isize>,
}

impl Watch {
    #[must_use]
    pub fn start(pid: Option<u32>) -> Self {
        Self {
            pid,
            known: open_menus().map(|menu| menu.0 as isize).collect(),
        }
    }

    /// Takes the menu off the screen as soon as it opens. `None` when none
    /// opens in `wait`, or when it must stay as it is. Blocks meanwhile.
    #[must_use]
    pub fn take(&self, wait: Duration) -> Option<NativeMenu> {
        let until = Instant::now() + wait;
        loop {
            let opened = open_menus().find(|&menu| {
                let pid = process_of(menu);
                !self.known.contains(&(menu.0 as isize))
                    && pid != std::process::id()
                    && self.pid.is_none_or(|wanted| wanted == pid)
            });
            if let Some(menu) = opened {
                return NativeMenu::take(menu);
            }
            if Instant::now() >= until {
                return None;
            }
            std::thread::sleep(POLL);
        }
    }
}

/// An open menu of another app, off the screen.
#[derive(Debug)]
pub struct NativeMenu {
    window: isize,
    menu: isize,
    pid: u32,
    pub items: Vec<Item>,
}

impl NativeMenu {
    fn take(window: HWND) -> Option<Self> {
        let mut answer = 0usize;
        // SAFETY: The message only asks for a handle; `answer` outlives it.
        unsafe {
            SendMessageTimeoutW(
                window,
                MN_GETHMENU,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                ANSWER_TIMEOUT_MS,
                Some(&mut answer),
            );
        }
        if answer == 0 {
            return None;
        }
        let items = read(HMENU(answer as *mut _))?;
        // SAFETY: Moves a window, keeping its size, order and focus. It fails
        // for an app running as administrator, whose menu then stays put.
        unsafe {
            SetWindowPos(
                window,
                None,
                OFF_SCREEN,
                OFF_SCREEN,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
            .ok()?;
        }
        Some(Self {
            window: window.0 as isize,
            menu: answer as isize,
            pid: process_of(window),
            items,
        })
    }

    fn hwnd(&self) -> HWND {
        HWND(self.window as *mut _)
    }

    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    #[must_use]
    pub fn is_submenu(&self, index: usize) -> bool {
        matches!(
            self.items.get(index),
            Some(Item::Action { submenu: true, .. })
        )
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        // SAFETY: Read-only checks on a window handle. Windows reuses menu
        // windows, so it must also still be where it was put.
        unsafe {
            let mut place = Default::default();
            IsWindow(Some(self.hwnd())).as_bool()
                && IsWindowVisible(self.hwnd()).as_bool()
                && GetWindowRect(self.hwnd(), &mut place).is_ok()
                && place.left <= OFF_SCREEN / 2
        }
    }

    /// The item the keyboard is on: the keys still go to the real menu.
    #[must_use]
    pub fn highlighted(&self) -> Option<usize> {
        (0..self.items.len()).find(|&index| {
            // SAFETY: Read-only query; a stale handle answers -1.
            let state =
                unsafe { GetMenuState(HMENU(self.menu as *mut _), index as u32, MF_BYPOSITION) };
            state != u32::MAX && state & MF_HILITE.0 != 0
        })
    }

    /// Chooses the item at `index`. For a submenu, returns that menu once open.
    #[must_use]
    pub fn choose(&self, index: usize) -> Option<Self> {
        let watch = Watch::start(Some(self.pid));
        let mut answer = 0usize;
        // SAFETY: Messages without pointers to the menu's window; `answer`
        // outlives the call.
        unsafe {
            SendMessageTimeoutW(
                self.hwnd(),
                MN_SELECTITEM,
                WPARAM(index),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                ANSWER_TIMEOUT_MS,
                Some(&mut answer),
            );
            let _ = PostMessageW(
                Some(self.hwnd()),
                WM_KEYDOWN,
                WPARAM(VK_RETURN.0 as usize),
                LPARAM(0),
            );
        }
        self.is_submenu(index)
            .then(|| watch.take(Duration::from_millis(700)))
            .flatten()
    }

    /// Closes the app's menu, and those it was opened from.
    pub fn cancel(&self) {
        if !self.is_open() {
            return;
        }
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` has its size set; the messages carry no pointers.
        unsafe {
            let thread = GetWindowThreadProcessId(self.hwnd(), None);
            if GetGUIThreadInfo(thread, &mut info).is_ok() && !info.hwndMenuOwner.is_invalid() {
                let _ = PostMessageW(
                    Some(info.hwndMenuOwner),
                    WM_CANCELMODE,
                    WPARAM(0),
                    LPARAM(0),
                );
            } else {
                let _ = PostMessageW(
                    Some(self.hwnd()),
                    WM_KEYDOWN,
                    WPARAM(VK_ESCAPE.0 as usize),
                    LPARAM(0),
                );
            }
        }
    }
}

fn process_of(window: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: `pid` is a valid out parameter.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid
}

/// The Win32 menus open in any app.
fn open_menus() -> impl Iterator<Item = HWND> {
    let mut last = None;
    std::iter::from_fn(move || {
        // SAFETY: A read-only lookup by class, after the previous result.
        last = unsafe { FindWindowExW(None, last, w!("#32768"), None) }.ok();
        last
    })
    // A window closed between two steps restarts the lookup from the top.
    .take(64)
    // SAFETY: Read-only check.
    .filter(|&menu| unsafe { IsWindowVisible(menu) }.as_bool())
}

/// The menu's items, or `None` if any is drawn by the app and has no text.
fn read(menu: HMENU) -> Option<Vec<Item>> {
    // SAFETY: Read-only queries; a stale handle answers -1.
    let count = unsafe { GetMenuItemCount(Some(menu)) };
    if !(1..=MAX_ITEMS).contains(&count) {
        return None;
    }
    (0..count as u32)
        .map(|index| {
            let mut text = [0u16; 256];
            // SAFETY: As above; the buffer's length goes with it.
            let (state, len) = unsafe {
                (
                    GetMenuState(menu, index, MF_BYPOSITION),
                    GetMenuStringW(menu, index, Some(&mut text), MF_BYPOSITION),
                )
            };
            item(
                state,
                &String::from_utf16_lossy(&text[..len.max(0) as usize]),
            )
        })
        .collect()
}

fn item(state: u32, text: &str) -> Option<Item> {
    if state == u32::MAX {
        return None;
    }
    // For a submenu the high byte is its number of items, not flags.
    let submenu = state & MF_POPUP.0 != 0;
    if !submenu && state & MF_SEPARATOR.0 != 0 {
        return Some(Item::Separator);
    }
    let label = text.replace('\t', "   ").trim().to_owned();
    (!label.is_empty()).then_some(Item::Action {
        label,
        checked: state & MF_CHECKED.0 != 0,
        enabled: state & (MF_GRAYED.0 | MF_DISABLED.0) == 0,
        submenu,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_states_are_read_and_an_unreadable_one_gives_the_menu_up() {
        assert_eq!(item(0x800, ""), Some(Item::Separator));
        assert_eq!(
            item(0x0008 | 0x0001, "&Mute\tCtrl+M"),
            Some(Item::Action {
                label: "&Mute   Ctrl+M".into(),
                checked: true,
                enabled: false,
                submenu: false,
            })
        );
        // Eight items: 0x800 would be a separator in any other item.
        assert_eq!(
            item(0x0810, "Devices"),
            Some(Item::Action {
                label: "Devices".into(),
                checked: false,
                enabled: true,
                submenu: true,
            })
        );
        assert_eq!(item(0x100, ""), None);
        assert_eq!(item(u32::MAX, "Gone"), None);
    }
}
