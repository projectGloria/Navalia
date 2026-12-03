use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use thiserror::Error;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT, WPARAM},
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        System::{
            Diagnostics::Debug::{SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetErrorMode},
            Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
        },
        UI::{
            Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP,
                SendInput, VIRTUAL_KEY, VK_A, VK_B, VK_D, VK_ESCAPE, VK_LWIN, VK_N, VK_S, VK_SPACE,
                VK_TAB,
            },
            Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::{
                ASFW_ANY, AllowSetForegroundWindow, EnumChildWindows, EnumWindows, FindWindowW,
                GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowLongW,
                GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
                PostMessageW, SMTO_ABORTIFHUNG, SW_MINIMIZE, SW_RESTORE, SW_SHOWNORMAL,
                SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
                SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageTimeoutW, SetForegroundWindow,
                SetWindowPos, ShowWindowAsync, SwitchToThisWindow, WM_CLOSE, WM_MOUSEMOVE, WM_NULL,
                WS_EX_TOPMOST,
            },
        },
    },
    core::{BOOL, HSTRING, PCWSTR, w},
};

#[derive(Debug, Error)]
#[error("could not open `{id}` (shell code {code})")]
pub struct LaunchError {
    id: String,
    code: isize,
}

/// Quotes one command-line argument according to Windows `CommandLineToArgvW`
/// rules, so trailing backslashes (such as `C:\`) never escape the closing quote.
#[must_use]
pub(crate) fn quote_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
            out.push('"');
            backslashes = 0;
        } else {
            out.extend(std::iter::repeat_n('\\', backslashes));
            out.push(ch);
            backslashes = 0;
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// The dock never takes the focus, so Windows may refuse the foreground to the
/// app it starts and open it behind other windows. The click that asked for it
/// was the dock's, which lets the dock hand that right on.
pub(crate) fn allow_foreground() {
    // SAFETY: No pointers; failure only means Windows keeps its default.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
}

pub fn open(id: &str) -> Result<(), LaunchError> {
    shell_execute(w!("open"), id, None, false)
}

/// Launches `id` without waiting for DDE/activation, for persistent worker threads.
pub fn open_fast(id: &str) -> Result<(), LaunchError> {
    shell_execute(w!("open"), id, None, true)
}

/// Opens `id` as administrator, with the UAC prompt, as the taskbar's
/// "Run as administrator" and Ctrl+Shift+click do.
pub fn open_as_admin(id: &str) -> Result<(), LaunchError> {
    shell_execute(w!("runas"), id, None, false)
}

fn shell_execute(
    verb: PCWSTR,
    id: &str,
    arguments: Option<&str>,
    async_launch: bool,
) -> Result<(), LaunchError> {
    allow_foreground();
    // SAFETY: Suppresses system modal error popups (e.g. broken shell extensions or missing ordinals).
    unsafe {
        let _ = SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX);
    }
    let file = HSTRING::from(id);
    let arguments = arguments.map(HSTRING::from);
    let f_mask = if async_launch {
        SEE_MASK_FLAG_NO_UI
    } else {
        SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI
    };
    let mut request = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // A disposable caller must finish activation (including DDE) before
        // its thread exits. This does not wait for the launched app to close.
        // SEE_MASK_FLAG_NO_UI suppresses shell error dialogs without hiding UAC prompts.
        fMask: f_mask,
        lpVerb: verb,
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: arguments
            .as_ref()
            .map_or(PCWSTR::null(), |value| PCWSTR(value.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: The strings live for the duration of the call.
    unsafe { ShellExecuteExW(&mut request) }.map_err(|error| LaunchError {
        id: id.to_owned(),
        code: error.code().0 as isize,
    })
}

/// Opens `files` with the executable `app`.
pub fn open_with(app: &str, files: &[String]) -> Result<(), LaunchError> {
    let arguments: Vec<String> = files.iter().map(|file| quote_arg(file)).collect();
    shell_execute(w!("open"), app, Some(&arguments.join(" ")), false)
}

/// `true` if the window in front belongs to a program running as
/// administrator (Task Manager, an admin terminal, an installer), or to one
/// the dock cannot even inspect, which is never less privileged.
fn foreground_is_elevated() -> bool {
    // SAFETY: Read-only queries on the foreground window.
    let pid = unsafe {
        let window = GetForegroundWindow();
        if window.is_invalid() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(window, Some(&mut pid));
        pid
    };
    process_is_elevated(pid)
}

/// See [`foreground_is_elevated`].
#[must_use]
pub fn process_is_elevated(pid: u32) -> bool {
    // SAFETY: Read-only queries; both handles are closed before returning.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return true;
        };
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token).is_ok();
        let _ = CloseHandle(process);
        if !opened {
            return true;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut size = 0u32;
        let read = GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
        .is_ok();
        let _ = CloseHandle(token);
        !read || elevation.TokenIsElevated != 0
    }
}

/// Presses the given keys together and releases them.
///
/// Windows drops simulated input aimed at a program running as administrator
/// (UIPI), so with one in front the Windows key did nothing. In that case the
/// dock first takes the focus itself, which it may because the user just
/// clicked it, and the keys then go to an ordinary process.
fn tap(keys: &[VIRTUAL_KEY]) {
    if foreground_is_elevated() {
        // SAFETY: Looks up the dock's own window and focuses it.
        unsafe {
            if let Ok(dock) = FindWindowW(crate::dock_link::DOCK_WINDOW_CLASS, None) {
                bring_to_front(dock);
            }
        }
    }
    let key = |vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let inputs: Vec<INPUT> = keys
        .iter()
        .map(|&vk| key(vk, KEYBD_EVENT_FLAGS(0)))
        .chain(keys.iter().rev().map(|&vk| key(vk, KEYEVENTF_KEYUP)))
        .collect();
    // SAFETY: The array lives for the duration of the call.
    unsafe {
        SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

/// Opens the Windows Start menu, exactly as the Windows key does.
pub fn open_start_menu() {
    tap(&[VK_LWIN]);
}

/// Quick settings on Windows 11, opened as the taskbar's own button opens it.
const QUICK_SETTINGS_URI: &str = "ms-actioncenter:controlcenter/&showFooter=true";
/// The notification center and calendar on Windows 11.
const NOTIFICATIONS_URI: &str = "ms-actioncenter:";
/// The Windows 11 quick settings window.
const QUICK_SETTINGS_CLASS: PCWSTR = w!("ControlCenterWindow");

/// Opens the Windows 11 quick settings panel (network, volume, battery), or
/// closes it when it was already open, as the taskbar's button does.
///
/// It is opened through its URI and not Win+A: a panel opened from the
/// keyboard puts a keyboard focus box on its first tile (the Wi-Fi button),
/// as if the user had tabbed to it. Win+A remains the fallback, and closes it.
pub fn open_quick_settings() {
    let was_open = QUICK_SETTINGS_OPEN_AT_PRESS.swap(false, Ordering::Relaxed);
    if quick_settings_open() {
        tap(&[VK_LWIN, VK_A]);
        return;
    }
    if was_open {
        // The press itself already dismissed it.
        return;
    }
    if !crate::system::is_windows_11() || open(QUICK_SETTINGS_URI).is_err() {
        tap(&[VK_LWIN, VK_A]);
        return;
    }
    focus_quick_settings_when_shown();
}

/// How long quick settings may take to appear after its URI is opened.
const QUICK_SETTINGS_SHOW_WAIT: Duration = Duration::from_millis(1500);

/// Gives quick settings the focus once it is on screen. Opened through its
/// URI from the menu bar, it can appear while another window keeps the
/// focus; it then never loses the focus either, which is what closes it, so
/// a click outside left it open.
fn focus_quick_settings_when_shown() {
    let asked = Instant::now();
    std::thread::spawn(move || {
        while asked.elapsed() < QUICK_SETTINGS_SHOW_WAIT {
            // SAFETY: Window lookups and one focus request, which fails
            // without effect if the window is gone.
            unsafe {
                if let Ok(panel) = FindWindowW(QUICK_SETTINGS_CLASS, None)
                    && IsWindowVisible(panel).as_bool()
                {
                    if GetForegroundWindow() != panel {
                        bring_to_front(panel);
                    }
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    });
}

/// Closes the shell flyouts Navalia opens (quick settings, the notification
/// center, the hidden icons) when the menu bar or the dock is clicked
/// elsewhere. Those windows never take the focus, so the click does not
/// reach Windows as a click outside the flyout.
pub fn dismiss_flyouts() {
    if quick_settings_open() {
        tap(&[VK_LWIN, VK_A]);
    }
    if notifications_open() {
        tap(&[VK_LWIN, VK_N]);
    }
    if open_overflow().is_some() {
        // UI Automation waits on Explorer, so it runs on its own thread.
        std::thread::spawn(|| {
            if !crate::chevron::press()
                && let Some(flyout) = open_overflow()
            {
                close_overflow(flyout);
            }
        });
    }
}

/// Closes the hidden-icons flyout as Escape does, where its button cannot
/// be pressed (see `toggle_hidden_icons`).
fn close_overflow(flyout: HWND) {
    // SAFETY: Focuses the flyout so that Escape reaches it and not the
    // app the user was working in.
    unsafe {
        if GetForegroundWindow() != flyout {
            bring_to_front(flyout);
        }
        if GetForegroundWindow() == flyout {
            tap(&[VK_ESCAPE]);
        }
    }
}

/// Opens the notification center and calendar on Windows 11, or closes it
/// when it was already open. Windows 10 keeps notifications in the Action
/// Center, which is Win+A there.
///
/// Like quick settings, it is opened through its URI and not Win+N, which
/// puts a keyboard focus box on its first button.
pub fn open_notifications() {
    let was_open = NOTIFICATIONS_OPEN_AT_PRESS.swap(false, Ordering::Relaxed);
    if !crate::system::is_windows_11() {
        tap(&[VK_LWIN, VK_A]);
        return;
    }
    if notifications_open() {
        tap(&[VK_LWIN, VK_N]);
        return;
    }
    if was_open {
        return;
    }
    if open(NOTIFICATIONS_URI).is_err() {
        tap(&[VK_LWIN, VK_N]);
    }
}

/// Whether the quick settings panel is on screen.
fn quick_settings_open() -> bool {
    // SAFETY: Read-only window lookups.
    unsafe {
        FindWindowW(QUICK_SETTINGS_CLASS, None)
            .is_ok_and(|window| IsWindowVisible(window).as_bool())
    }
}

/// Whether the notification center is open. Its window has a generic class
/// and a translated title, but it takes the focus while open and belongs to
/// the shell's experience host.
fn notifications_open() -> bool {
    // SAFETY: Read-only queries on the foreground window and its process; the
    // process handle is closed before returning.
    unsafe {
        let window = GetForegroundWindow();
        if window.is_invalid() || !IsWindowVisible(window).as_bool() {
            return false;
        }
        let mut class = [0u16; 64];
        let len = GetClassNameW(window, &mut class);
        let len = usize::try_from(len).unwrap_or(0).min(class.len());
        if String::from_utf16_lossy(&class[..len]) != "Windows.UI.Core.CoreWindow" {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(window, Some(&mut pid));
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let image = crate::paths::query_process_image(process);
        let _ = CloseHandle(process);
        image.is_some_and(|path| {
            path.rsplit('\\')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("ShellExperienceHost.exe"))
        })
    }
}

/// Windows Search, as the taskbar's search button: Win+S.
pub fn open_search() {
    tap(&[VK_LWIN, VK_S]);
}

/// Task View (open windows and virtual desktops): Win+Tab.
pub fn open_task_view() {
    tap(&[VK_LWIN, VK_TAB]);
}

/// Opens the Windows Bluetooth settings page.
pub fn open_bluetooth() {
    let _ = open("ms-settings:bluetooth");
}

/// Power & battery in Settings (Power & sleep on Windows 10), as clicking the
/// battery on macOS shows its power options (issue #55).
pub fn open_power_settings() {
    let _ = open("ms-settings:powersleep");
}

/// The list of available networks, as the Wi-Fi icon shows it on macOS,
/// instead of all of quick settings (which the control center icon already
/// opens, issue #55). Falls back to quick settings if the URI is unavailable.
pub fn open_network_list() {
    if open("ms-availablenetworks:").is_err() {
        open_quick_settings();
    }
}

/// Shows the desktop, or brings the windows back: what the taskbar's corner
/// button does (Win+D).
pub fn show_desktop() {
    tap(&[VK_LWIN, VK_D]);
}

/// How long the taskbar takes to put the focus on its notification area.
const HIDDEN_ICONS_DELAY: Duration = Duration::from_millis(250);
/// How long Win+B may take to give the taskbar the focus at all; past it the
/// key that opens the flyout is not sent, since it would reach another app.
const HIDDEN_ICONS_FOCUS_WAIT: Duration = Duration::from_millis(800);
/// How long the flyout is kept under the arrow while Windows finishes
/// opening it (it may place it again during its animation).
const HIDDEN_ICONS_HOLD: Duration = Duration::from_millis(1200);
/// Space between the menu bar and the flyout, in physical pixels.
const HIDDEN_ICONS_GAP: i32 = 6;
/// The hidden-icons flyout: Windows 11, then Windows 10.
const OVERFLOW_CLASSES: [PCWSTR; 2] = [
    w!("TopLevelWindowForOverflowXamlIsland"),
    w!("NotifyIconOverflowWindow"),
];

/// The notification area's hidden icons, the taskbar's "^" button, opened or
/// closed by pressing that button through UI Automation, as a click on it
/// would. The taskbar itself stays invisible while Navalia runs; only its
/// flyout shows.
///
/// No key is sent. The flyout remembers how it was last used: opened or
/// closed from the keyboard even once, it draws a keyboard focus box on an
/// icon every time it opens. Where the button cannot be pressed (Windows 10),
/// the keyboard remains the fallback (see `open_with_keyboard`).
///
/// Windows opens the flyout at the bottom of the screen, above where the
/// taskbar would be, so it is then moved under the arrow that opened it:
/// `anchor` is the arrow's centre and the bottom of the menu bar.
pub fn toggle_hidden_icons(anchor: (i32, i32)) {
    let open_now = open_overflow().is_some();
    if !open_now {
        OPENING_HIDDEN_ICONS.store(true, Ordering::Relaxed);
    }
    // Explorer gives the flyout the focus, which it must have or it closes
    // at once; the dock may pass that right on because the user just clicked.
    // SAFETY: Only widens who may take the focus, for this one input.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    // UI Automation waits on Explorer, so it runs on a short-lived thread.
    std::thread::spawn(move || {
        if open_now {
            if !crate::chevron::press()
                && let Some(flyout) = open_overflow()
            {
                close_overflow(flyout);
            }
            return;
        }
        if crate::chevron::press() {
            hold_under_arrow(anchor);
        } else {
            open_with_keyboard(anchor);
        }
        OPENING_HIDDEN_ICONS.store(false, Ordering::Relaxed);
    });
}

/// Keeps the opening flyout under the arrow, and gives it the focus if
/// Explorer could not: without it the flyout closes again by itself.
fn hold_under_arrow(anchor: (i32, i32)) {
    let until = Instant::now() + HIDDEN_ICONS_HOLD;
    let mut focused = false;
    let mut saw_flyout = false;
    let mut cue_cleared_at: Option<Instant> = None;
    let mut cue_recleared = false;
    while Instant::now() < until {
        if let Some(flyout) = open_overflow() {
            saw_flyout = true;
            // SAFETY: A read-only lookup and one focus request on a live
            // window; the request fails without effect if Windows refuses it.
            unsafe {
                if !focused && GetForegroundWindow() != flyout {
                    bring_to_front(flyout);
                }
            }
            if !focused {
                clear_overflow_focus_cue(flyout);
                cue_cleared_at = Some(Instant::now());
            } else if !cue_recleared
                && cue_cleared_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(40))
            {
                clear_overflow_focus_cue(flyout);
                cue_recleared = true;
            }
            focused = true;
            keep_above(flyout, anchor);
        } else if saw_flyout {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Suppresses the keyboard focus rectangle that UIA Invoke / Win+B+Space
/// leaves on the first icon of the Windows 11 overflow flyout.
fn clear_overflow_focus_cue(flyout: HWND) {
    const WM_CHANGEUISTATE: u32 = 0x0127;
    const UIS_SET: usize = 1;
    const UISF_HIDEFOCUS: usize = 0x1;
    const UISF_HIDEACCEL: usize = 0x2;
    let ui_state = WPARAM(UIS_SET | ((UISF_HIDEFOCUS | UISF_HIDEACCEL) << 16));
    let corner = LPARAM((1 << 16) | 1);

    unsafe extern "system" fn clear_child(hwnd: HWND, ui_state: LPARAM) -> BOOL {
        let corner = LPARAM((1 << 16) | 1);
        // SAFETY: Asynchronous posts to live child windows of the flyout.
        unsafe {
            let _ = PostMessageW(
                Some(hwnd),
                WM_CHANGEUISTATE,
                WPARAM(ui_state.0 as usize),
                LPARAM(0),
            );
            let _ = PostMessageW(Some(hwnd), WM_MOUSEMOVE, WPARAM(0), corner);
        }
        true.into()
    }

    // SAFETY: Asynchronous posts to the live flyout window and its children.
    unsafe {
        let _ = PostMessageW(Some(flyout), WM_CHANGEUISTATE, ui_state, LPARAM(0));
        let _ = PostMessageW(Some(flyout), WM_MOUSEMOVE, WPARAM(0), corner);
        let _ = EnumChildWindows(Some(flyout), Some(clear_child), LPARAM(ui_state.0 as isize));
    }
}

/// The fallback where the button cannot be pressed: Win+B moves the focus to
/// it and Space opens it. Not Enter: the button opens on Enter's key-down,
/// the flyout then puts the focus on its first icon, and Enter's key-up
/// started that app (issue #52). Space opens it on its key-up.
fn open_with_keyboard(anchor: (i32, i32)) {
    // Win+B gives the hidden taskbar the focus on purpose: the dock must
    // leave it there until Space has opened the flyout.
    tap(&[VK_LWIN, VK_B]);
    let pressed = Instant::now();
    // Space goes only to the taskbar: in any other window it would press
    // whatever has the focus there.
    // SAFETY: Read-only lookup of the foreground window.
    while !crate::taskbar::is_taskbar(unsafe { GetForegroundWindow() }) {
        if pressed.elapsed() >= HIDDEN_ICONS_FOCUS_WAIT {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(HIDDEN_ICONS_DELAY.saturating_sub(pressed.elapsed()));
    tap(&[VK_SPACE]);
    hold_under_arrow(anchor);
}

/// From Win+B until the hidden-icons flyout has had time to open.
static OPENING_HIDDEN_ICONS: AtomicBool = AtomicBool::new(false);

/// Whether the taskbar has the focus because Navalia is opening its
/// hidden-icons flyout (see `toggle_hidden_icons`).
#[must_use]
pub fn opening_hidden_icons() -> bool {
    OPENING_HIDDEN_ICONS.load(Ordering::Relaxed)
}

/// Gives the focus to the first of `windows` (front to back) that is on
/// screen, or to the desktop when none is, as a click on it would.
pub fn focus_front_or_desktop(windows: &[isize]) {
    // SAFETY: Read-only checks and one focus request; they have no effect on
    // a window that is gone, or when Windows refuses the request.
    unsafe {
        let front = windows
            .iter()
            .map(|&raw| HWND(raw as *mut _))
            .find(|&hwnd| {
                IsWindowVisible(hwnd).as_bool()
                    && !IsIconic(hwnd).as_bool()
                    && !crate::tracker::is_cloaked(hwnd)
            })
            .unwrap_or_else(|| GetShellWindow());
        if !front.is_invalid() {
            bring_to_front(front);
        }
    }
}

/// Whether quick settings was open when the mouse button went down
/// on the menu bar: if that press dismissed it, the click must not reopen it.
static QUICK_SETTINGS_OPEN_AT_PRESS: AtomicBool = AtomicBool::new(false);
/// The same for the notification center.
static NOTIFICATIONS_OPEN_AT_PRESS: AtomicBool = AtomicBool::new(false);

/// Call on mouse-button down over the menu bar, before its click.
pub fn note_menu_bar_press() {
    QUICK_SETTINGS_OPEN_AT_PRESS.store(quick_settings_open(), Ordering::Relaxed);
    NOTIFICATIONS_OPEN_AT_PRESS.store(notifications_open(), Ordering::Relaxed);
}

/// The hidden-icons flyout, if it is open.
fn open_overflow() -> Option<HWND> {
    OVERFLOW_CLASSES.iter().find_map(|&class| {
        // SAFETY: Read-only window lookups.
        unsafe {
            FindWindowW(class, None)
                .ok()
                .filter(|&window| IsWindowVisible(window).as_bool())
        }
    })
}

/// Opens Windows Volume Mixer (`sndvol.exe`) and positions it at the bottom-left
/// of the primary monitor, above `anchor_top` (the top of Navalia's menu bar).
pub fn open_volume_mixer(anchor_top: i32) {
    allow_foreground();
    let _ = std::thread::Builder::new()
        .name("navalia-volume-mixer".into())
        .spawn(move || {
            let existing = find_volume_mixer_window();
            if let Some(hwnd) = existing {
                // SAFETY: Validated top-level window handle.
                unsafe {
                    if IsIconic(hwnd).as_bool() {
                        let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                    }
                    let _ = place_volume_mixer(hwnd, anchor_top);
                    let _ = bring_to_front(hwnd);
                }
                return;
            }
            if let Err(error) = open_fast("sndvol.exe") {
                crate::log::line(&format!("volume mixer: {error}"));
                return;
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut found = None;
            while Instant::now() < deadline {
                if let Some(hwnd) = find_volume_mixer_window() {
                    found = Some(hwnd);
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            let Some(hwnd) = found else {
                return;
            };
            // `sndvol.exe` can apply its saved registry position shortly after
            // first becoming visible; hold it at the bottom-left while it settles.
            let settle = Instant::now() + Duration::from_millis(300);
            let mut focused = false;
            while Instant::now() < settle {
                // SAFETY: Checks handle validity before repositioning or focusing.
                if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
                    break;
                }
                let _ = place_volume_mixer(hwnd, anchor_top);
                if !focused {
                    // SAFETY: Brings the newly opened Volume Mixer window to front.
                    unsafe {
                        let _ = bring_to_front(hwnd);
                    }
                    focused = true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
}

fn find_volume_mixer_window() -> Option<HWND> {
    unsafe extern "system" fn check(hwnd: HWND, found: LPARAM) -> BOOL {
        // SAFETY: `found` points to `Option<HWND>` on the caller's stack.
        let slot = unsafe { &mut *(found.0 as *mut Option<HWND>) };
        // SAFETY: Read-only window and process queries.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                return true.into();
            }
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_err()
                || rect.right <= rect.left
                || rect.bottom <= rect.top
            {
                return true.into();
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 {
                return true.into();
            }
            let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return true.into();
            };
            let image = crate::paths::query_process_image(process);
            let _ = CloseHandle(process);
            if let Some(image) = image
                && std::path::Path::new(&image)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case("sndvol.exe"))
            {
                *slot = Some(hwnd);
                return false.into();
            }
        }
        true.into()
    }

    let mut found: Option<HWND> = None;
    // SAFETY: `found` stays alive for the synchronous `EnumWindows` call.
    unsafe {
        let _ = EnumWindows(Some(check), LPARAM(&raw mut found as isize));
    }
    found
}

fn bottom_left_position(
    screen: RECT,
    anchor_top: i32,
    width: i32,
    height: i32,
    gap: i32,
) -> (i32, i32) {
    let left =
        (screen.left + gap).clamp(screen.left, (screen.right - gap - width).max(screen.left));
    let bottom_limit = anchor_top.min(screen.bottom) - gap;
    let top = (bottom_limit - height).clamp(
        screen.top + gap,
        (screen.bottom - gap - height).max(screen.top),
    );
    (left, top)
}

fn place_volume_mixer(hwnd: HWND, anchor_top: i32) -> bool {
    let Some(monitor) = crate::system::primary_monitor() else {
        return false;
    };
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid out parameter.
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return false;
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        return false;
    }
    let (left, top) =
        bottom_left_position(monitor.screen, anchor_top, width, height, HIDDEN_ICONS_GAP);
    if (rect.left, rect.top) == (left, top) {
        return true;
    }
    // SAFETY: Moves `sndvol.exe` to the bottom-left while preserving its size.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            left,
            top,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS,
        );
    }
    false
}

/// Moves `flyout` (keeping its size) so it hangs centred under `anchor`,
/// inside the primary monitor. Returns whether it is already there.
fn keep_above(flyout: HWND, (center, anchor_top): (i32, i32)) -> bool {
    let Some(monitor) = crate::system::primary_monitor() else {
        return false;
    };
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid out parameter.
    if unsafe { GetWindowRect(flyout, &mut rect) }.is_err() {
        return false;
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let screen = monitor.screen;
    let left = (center - width / 2).clamp(
        screen.left + HIDDEN_ICONS_GAP,
        (screen.right - HIDDEN_ICONS_GAP - width).max(screen.left),
    );
    let top = (anchor_top - height - HIDDEN_ICONS_GAP).max(screen.top + HIDDEN_ICONS_GAP);
    if (rect.left, rect.top) == (left, top) {
        return true;
    }
    // SAFETY: Moves a window of the same user session; its size and
    // z-order stay as Windows set them.
    unsafe {
        let _ = SetWindowPos(
            flyout,
            None,
            left,
            top,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
    }
    false
}

pub fn reveal(path: &str) -> Result<(), LaunchError> {
    shell_execute(
        w!("open"),
        "explorer.exe",
        Some(&format!("/select,{}", quote_arg(path))),
        false,
    )
}

/// Asks the windows to close, as the close button does; each app can prompt
/// the user to save changes.
pub fn close(windows: &[isize]) {
    for &hwnd in windows {
        // SAFETY: Only a message is sent; if the window no longer exists, the call has no effect.
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Brings an app's windows to the foreground. `windows` is ordered from front
/// to back; the first window receives focus.
///
/// If all windows are minimized, restores only the first one, as macOS does.
pub fn activate(windows: &[isize]) {
    activate_with(windows, |front| {
        // SAFETY: The activation helper validates the handle before calling us.
        unsafe { bring_to_front(front) }
    });
}

fn activate_with(windows: &[isize], request_focus: impl FnOnce(HWND) -> bool) {
    let handles = || windows.iter().map(|&raw| HWND(raw as *mut _));
    // SAFETY: Requests targeting another process are queued, so its hung UI
    // cannot block the dock. Calls on a closed window fail without effect.
    unsafe {
        let valid = |hwnd: HWND| IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool();
        let Some(front) = handles()
            .find(|&hwnd| {
                valid(hwnd) && !IsIconic(hwnd).as_bool() && !crate::tracker::is_cloaked(hwnd)
            })
            .or_else(|| handles().find(|&hwnd| valid(hwnd) && !IsIconic(hwnd).as_bool()))
            .or_else(|| handles().find(|&hwnd| valid(hwnd)))
        else {
            return;
        };
        if IsIconic(front).as_bool() && !ShowWindowAsync(front, SW_RESTORE).as_bool() {
            // As in native Alt+Tab, this also restores elevated applications.
            SwitchToThisWindow(front, true);
        }
        // Restoration and focus are separate requests. A transient shell
        // flyout can reject activation, but must not leave the app minimized.
        if !request_focus(front) || windows.len() <= 1 {
            return;
        }
        // Foreground activation is asynchronous across input queues. Wait
        // briefly for it to settle; never stack background peers on refusal.
        if SendMessageTimeoutW(
            front,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            100,
            None,
        )
        .0 == 0
        {
            return;
        }
        stack_group_behind(front, windows, || GetForegroundWindow());
    }
}

/// Requests focus once. A later user action, such as Alt+Tab, must win over
/// this request; synthetic mouse input must not force it back.
unsafe fn bring_to_front(hwnd: HWND) -> bool {
    // SAFETY: Calls on another window; they fail without effect if it is gone.
    if unsafe { SetForegroundWindow(hwnd).as_bool() } {
        return true;
    }
    // Elevated and UAC windows reject SetForegroundWindow from a medium-integrity
    // process; SwitchToThisWindow uses the Alt+Tab activation path.
    unsafe {
        SwitchToThisWindow(hwnd, true);
        GetForegroundWindow() == hwnd
    }
}

/// Stack peers beneath the confirmed foreground window, never above it.
/// This also keeps all peers behind the next app when native Alt+Tab wins.
fn stack_group_behind(front: HWND, windows: &[isize], foreground: impl Fn() -> HWND) {
    // SAFETY: Read-only checks and queued positioning of live top-level windows.
    unsafe {
        if foreground() != front || GetWindowLongW(front, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0
        {
            return;
        }
        let mut previous = front;
        for &raw in windows {
            let hwnd = HWND(raw as *mut _);
            if foreground() != front {
                break;
            }
            if hwnd == front
                || !IsWindow(Some(hwnd)).as_bool()
                || !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || crate::tracker::is_cloaked(hwnd)
                || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0
            {
                continue;
            }
            if SetWindowPos(
                hwnd,
                Some(previous),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
            )
            .is_ok()
            {
                previous = hwnd;
            }
        }
    }
}

/// Minimizes an app's windows, as clicking the active app's taskbar button
/// does. Asynchronous, so an app that is not responding cannot block the dock.
pub fn minimize(windows: &[isize]) {
    for &raw in windows {
        let hwnd = HWND(raw as *mut _);
        // SAFETY: Calls on another window; they fail without effect if it is gone.
        unsafe {
            if IsWindowVisible(hwnd).as_bool()
                && !IsIconic(hwnd).as_bool()
                && !crate::tracker::is_cloaked(hwnd)
            {
                let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, EnumWindows, HWND_TOP, HWND_TOPMOST, SW_SHOWNOACTIVATE,
            ShowWindow, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW,
        },
        core::BOOL,
    };

    struct Desktop {
        windows: Vec<HWND>,
    }

    impl Desktop {
        fn new() -> windows::core::Result<Self> {
            let mut desktop = Self {
                windows: Vec::new(),
            };
            // Only test-owned windows are moved or activated. The third covers
            // both side-by-side peers, like a maximized browser.
            for (index, (x, width)) in [(40, 240), (280, 240), (40, 480)].into_iter().enumerate() {
                let hwnd = unsafe {
                    CreateWindowExW(
                        WS_EX_TOOLWINDOW,
                        w!("STATIC"),
                        &HSTRING::from(format!("Navalia stacking test {index}")),
                        WS_OVERLAPPEDWINDOW,
                        x,
                        40,
                        width,
                        240,
                        None,
                        None,
                        None,
                        None,
                    )?
                };
                desktop.windows.push(hwnd);
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
            Ok(desktop)
        }

        fn order(&self) -> windows::core::Result<Vec<isize>> {
            unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
                // SAFETY: The vector outlives the synchronous enumeration.
                unsafe {
                    (*(data.0 as *mut Vec<isize>)).push(hwnd.0 as isize);
                }
                true.into()
            }
            let mut order: Vec<isize> = Vec::new();
            unsafe {
                EnumWindows(Some(collect), LPARAM(&raw mut order as isize))?;
            }
            order.retain(|raw| self.windows.iter().any(|hwnd| hwnd.0 as isize == *raw));
            Ok(order)
        }
    }

    impl Drop for Desktop {
        fn drop(&mut self) {
            unsafe {
                for &hwnd in &self.windows {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }

    #[test]
    #[ignore = "requires a Windows desktop; cloaks only a test-owned window without taking focus"]
    fn native_workspace_activation_prefers_visible_peers_and_preserves_background_cloaks()
    -> windows::core::Result<()> {
        use std::cell::Cell;
        use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};

        let desktop = Desktop::new()?;
        let [cloaked, visible, _] = desktop.windows[..] else {
            unreachable!("three test windows");
        };
        let cloak = windows::core::BOOL::from(true);
        // SAFETY: Only the fixture's own window is cloaked, never user apps.
        unsafe {
            DwmSetWindowAttribute(
                cloaked,
                DWMWA_CLOAK,
                (&raw const cloak).cast(),
                size_of::<windows::core::BOOL>() as u32,
            )?;
        }
        assert!(crate::tracker::is_cloaked(cloaked));
        let group = [cloaked.0 as isize, visible.0 as isize];
        let selected = Cell::new(HWND::default());
        activate_with(&group, |target| {
            selected.set(target);
            false // Record the request without changing the user's foreground.
        });
        assert_eq!(selected.get(), visible);
        activate_with(&group[..1], |target| {
            selected.set(target);
            false
        });
        assert_eq!(
            selected.get(),
            cloaked,
            "a remote-only window remains activatable"
        );
        let before = desktop.order()?;
        stack_group_behind(visible, &group, || visible);
        assert_eq!(desktop.order()?, before, "do not reposition a cloaked peer");
        minimize(&group[..1]);
        assert!(!unsafe { IsIconic(cloaked) }.as_bool());
        assert!(crate::tracker::is_cloaked(cloaked));
        Ok(())
    }

    #[test]
    #[ignore = "Requires a Windows desktop; briefly restores only a test-owned window"]
    fn native_minimized_window_restores_even_when_the_focus_request_is_refused()
    -> windows::core::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SW_SHOWMINNOACTIVE,
        };
        let desktop = Desktop::new()?;
        let target = desktop.windows[0];
        // SAFETY: Minimize only a window this fixture owns without activating it.
        unsafe {
            let _ = ShowWindow(target, SW_SHOWMINNOACTIVE);
        }
        assert!(unsafe { IsIconic(target) }.as_bool());
        activate_with(&[target.0 as isize], |_| false);
        let deadline = Instant::now() + Duration::from_millis(300);
        let mut message = MSG::default();
        // SAFETY: Drain this test thread's queue so asynchronous restoration
        // can complete. All windows are destroyed by the fixture afterwards.
        while unsafe { IsIconic(target) }.as_bool() && Instant::now() < deadline {
            unsafe {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
            }
            std::thread::yield_now();
        }
        assert!(!unsafe { IsIconic(target) }.as_bool());
        Ok(())
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop; positions only test-owned windows"]
    fn native_group_should_not_restack_after_foreground_changes() -> windows::core::Result<()> {
        let desktop = Desktop::new()?;
        let [left, right, cover] = desktop.windows[..] else {
            unreachable!("three test windows");
        };
        let group = [right.0 as isize, left.0 as isize];
        // Inject the foreground identity to exercise the real native stacking
        // without fighting the foreground lock or interrupting the user's app.
        unsafe {
            SetWindowPos(
                right,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )?;
        }
        stack_group_behind(right, &group, || right);
        assert_eq!(
            desktop.order()?,
            [right.0 as isize, left.0 as isize, cover.0 as isize]
        );
        // The next app's position must cover both side-by-side peers.
        unsafe {
            SetWindowPos(
                cover,
                Some(HWND_TOP),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )?;
        }
        let order = desktop.order()?;
        assert_eq!(order[0], cover.0 as isize);
        // A stale activation must not restack the old group over the browser.
        stack_group_behind(right, &group, || cover);
        assert_eq!(desktop.order()?, order);
        // An app's explicit always-on-top choice must not spread to peers.
        unsafe {
            SetWindowPos(
                left,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )?;
        }
        stack_group_behind(left, &[left.0 as isize, right.0 as isize], || left);
        assert_eq!(
            unsafe { GetWindowLongW(right, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0,
            0
        );
        Ok(())
    }

    #[test]
    fn quote_arg_handles_drive_roots_spaces_and_quotes() {
        assert_eq!(quote_arg(r"C:\"), r#""C:\\""#);
        assert_eq!(quote_arg(r"C:\My Folder\"), r#""C:\My Folder\\""#);
        assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote_arg(r"foo\\"), r#""foo\\\\""#);
    }

    #[test]
    fn volume_mixer_opens_at_bottom_left() {
        let screen = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert_eq!(
            bottom_left_position(screen, 1046, 520, 360, 8),
            (8, 1046 - 8 - 360)
        );
        // Oversized or tall anchor clamps cleanly inside the monitor.
        assert_eq!(bottom_left_position(screen, 200, 520, 360, 8), (8, 8));
    }
}
