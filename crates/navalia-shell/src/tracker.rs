//! Open windows and the apps they belong to.
//!
//! An app identifier is a shell name that can be opened and resolved to an icon
//! and display name: the lowercase executable path or, for packaged (Store) apps
//! and web apps that Windows lists on their own, `shell:AppsFolder\<AppUserModelID>`.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, POINT, RECT, WAIT_TIMEOUT,
            WPARAM,
        },
        Graphics::{
            Dwm::{
                DWM_CLOAKED_SHELL, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
                DwmGetWindowAttribute,
            },
            Gdi::ClientToScreen,
        },
        Storage::EnhancedStorage::{PKEY_AppUserModel_ID, PKEY_AppUserModel_RelaunchCommand},
        System::Threading::{
            GetCurrentProcessId, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, RegisterWaitForSingleObject, UnregisterWaitEx, WT_EXECUTEONLYONCE,
            WaitForSingleObject,
        },
        UI::{
            Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
            WindowsAndMessaging::{
                EnumChildWindows, EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW,
                GetClientRect, GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowPlacement,
                GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
                IsIconic, IsWindow, IsWindowVisible, IsZoomed, PostMessageW, SM_CXPADDEDBORDER,
                SM_CXSIZEFRAME, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
                SWP_NOSIZE, SetWindowPos, WINDOWPLACEMENT, WM_CLOSE, WPF_RESTORETOMAXIMIZED,
                WS_CAPTION, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
                WS_MAXIMIZE, WS_SYSMENU, WS_THICKFRAME,
            },
        },
    },
    core::BOOL,
};

pub(crate) const APPS_FOLDER: &str = "shell:AppsFolder\\";
const FRAME_HOST_CLASS: &str = "ApplicationFrameWindow";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackedWindow {
    pub hwnd: isize,
    pub app_id: String,
    pub minimized: bool,
}

#[must_use]
pub fn normalize_id(id: &str) -> String {
    // Shortcuts kept as pins (see `pins::shortcut_id`) keep their case: the
    // shell shows their file name as the label.
    if id.starts_with(APPS_FOLDER) || is_shortcut(id) {
        id.to_owned()
    } else {
        id.to_lowercase()
    }
}

#[derive(Debug, Clone)]
struct CachedAppId {
    pid: u32,
    id: String,
    from_aumid: bool,
    first_seen: Instant,
}

/// Lists app windows and tracks which app each window belongs to.
///
/// Identifying a window's app requires opening its process or querying shell
/// properties, which makes each lookup expensive. The cache limits this to once
/// per window, when it appears.
#[derive(Debug, Default)]
pub struct WindowTracker {
    app_ids: HashMap<isize, CachedAppId>,
    scratch: Vec<HWND>,
    has_pending: bool,
}

impl WindowTracker {
    /// Whether the most recent scan saw an eligible window whose app identity
    /// could not be resolved yet (for example, a UWP frame before its child attaches).
    #[must_use]
    pub fn has_pending_identities(&self) -> bool {
        self.has_pending
    }

    pub fn list(&mut self) -> Vec<TrackedWindow> {
        self.list_with_workspaces(false)
    }

    /// Optionally includes shell-cloaked windows on other Windows/tiling-WM
    /// workspaces. App-cloaked and inherited-cloak windows remain excluded.
    pub fn list_with_workspaces(&mut self, show_other_workspaces: bool) -> Vec<TrackedWindow> {
        unsafe extern "system" fn collect(hwnd: HWND, list: LPARAM) -> BOOL {
            // SAFETY: `list` points to the Vec passed by `list` and remains
            // alive for the entire synchronous enumeration.
            unsafe { (*(list.0 as *mut Vec<HWND>)).push(hwnd) };
            true.into()
        }

        self.has_pending = false;
        self.scratch.clear();
        let all = &mut self.scratch;
        // SAFETY: The Vec pointer remains valid until EnumWindows returns.
        unsafe {
            let _ = EnumWindows(Some(collect), LPARAM((&raw mut *all) as isize));
        }

        let now = Instant::now();
        let windows: Vec<TrackedWindow> = all
            .iter()
            .copied()
            .filter(|&hwnd| is_app_window(hwnd, show_other_workspaces))
            .filter_map(|hwnd| {
                let key = hwnd.0 as isize;
                let mut current_pid = 0u32;
                // SAFETY: Read-only thread/process query for a live window.
                unsafe { GetWindowThreadProcessId(hwnd, Some(&mut current_pid)) };
                let app_id = match self.app_ids.get_mut(&key) {
                    Some(cached) if cached.pid == current_pid => {
                        // Apps like Edge/Chrome PWAs and LibreOffice can set
                        // PKEY_AppUserModel_ID shortly after their window appears.
                        if !cached.from_aumid
                            && now.duration_since(cached.first_seen) < Duration::from_secs(5)
                            && !has_class_in(hwnd, &[FRAME_HOST_CLASS])
                            && let Some(aumid) = window_aumid(hwnd)
                        {
                            let candidate = format!("{APPS_FOLDER}{aumid}");
                            if !is_program(&cached.id)
                                || crate::pins::is_separate_app(&aumid, &cached.id)
                            {
                                cached.id = candidate;
                                cached.from_aumid = true;
                            }
                        }
                        cached.id.clone()
                    }
                    // Either unseen, or the HWND was recycled for a different PID.
                    _ => {
                        let Some(id) = app_id(hwnd) else {
                            self.has_pending = true;
                            return None;
                        };
                        let from_aumid = id.starts_with(APPS_FOLDER);
                        self.app_ids.insert(
                            key,
                            CachedAppId {
                                pid: current_pid,
                                id: id.clone(),
                                from_aumid,
                                first_seen: now,
                            },
                        );
                        id
                    }
                };
                Some(TrackedWindow {
                    hwnd: key,
                    app_id,
                    minimized: unsafe { IsIconic(hwnd).as_bool() },
                })
            })
            .collect();

        // Remove destroyed windows (including cloaked windows only when closed,
        // so virtual-desktop switches keep cached identities).
        self.app_ids
            // SAFETY: Read-only handle validity check.
            .retain(|&hwnd, _| unsafe { IsWindow(Some(HWND(hwnd as *mut _))).as_bool() });
        windows
    }
}

#[must_use]
pub fn title(hwnd: isize) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: The buffer remains alive during the call, which returns the number of characters written.
    let len = unsafe { GetWindowTextW(HWND(hwnd as *mut _), &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

/// Restored-state rectangle of a window, also valid while it is minimized.
/// Workspace coordinates match screen coordinates here: the work area starts at
/// the screen's top-left corner because the dock reserves only the bottom edge.
#[must_use]
pub fn normal_rect(hwnd: isize) -> Option<RECT> {
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: The structure has its size initialized and lives for the call.
    unsafe { GetWindowPlacement(HWND(hwnd as *mut _), &mut placement) }.ok()?;
    // Placement uses workspace coordinates, whose origin is the top-left
    // corner of the work area: below the menu bar when it is shown.
    let (dx, dy) = crate::system::primary_monitor().map_or((0, 0), |monitor| {
        (
            monitor.work_left - monitor.screen.left,
            monitor.work_top - monitor.screen.top,
        )
    });
    let local = placement.rcNormalPosition;
    let rect = RECT {
        left: local.left + dx,
        top: local.top + dy,
        right: local.right + dx,
        bottom: local.bottom + dy,
    };
    (rect.right > rect.left && rect.bottom > rect.top).then_some(rect)
}

/// Where a window is on screen now, and whether it is maximized; `None`
/// while it is minimized. Taken whenever the dock looks at its windows, so a
/// minimize knows where a snapped window was: Windows keeps a snapped
/// window's pre-snap rectangle as its "normal" one.
#[must_use]
pub fn screen_rect(hwnd: isize) -> Option<(RECT, bool)> {
    let window = HWND(hwnd as *mut _);
    // SAFETY: Read-only queries on a window handle.
    unsafe {
        if IsIconic(window).as_bool() {
            return None;
        }
        let mut rect = RECT::default();
        GetWindowRect(window, &mut rect).ok()?;
        Some((rect, IsZoomed(window).as_bool()))
    }
}

/// The part of a window that shows on screen: its frame without the
/// invisible resize borders Windows 10 and 11 put around it (some 7 px on
/// each side but the top at 100 %), which `screen_rect` includes. `None`
/// while it is minimized.
#[must_use]
pub fn visible_rect(hwnd: isize) -> Option<RECT> {
    let window = HWND(hwnd as *mut _);
    let (whole, _) = screen_rect(hwnd)?;
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid output of the attribute's size.
    let framed = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
    };
    Some(if framed.is_ok() { rect } else { whole })
}

/// Whether the program `app_id` (an executable path, as `normalize_id`
/// writes it) has a process running, windows or not: an app that lives in
/// the notification area, such as Rainmeter. Packaged apps are not looked
/// up: always `false`.
///
/// One process snapshot; only processes with the same file name are opened.
#[must_use]
pub fn is_running(app_id: &str) -> bool {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    if app_id.starts_with(APPS_FOLDER) {
        return false;
    }
    let Some(name) = std::path::Path::new(app_id)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_lowercase)
    else {
        return false;
    };
    // SAFETY: The snapshot is closed below; `entry` has its size set and
    // belongs to it.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return false;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = false;
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more && !found {
            let len = entry
                .szExeFile
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(entry.szExeFile.len());
            if String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase() == name {
                found = process_image(entry.th32ProcessID)
                    .is_some_and(|image| normalize_id(&image) == app_id);
            }
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

/// Returns the subset of `ids` (normalized executable paths) that currently
/// have at least one running process, using a single process snapshot.
#[must_use]
pub fn running_processes(ids: &[String]) -> Vec<String> {
    running_processes_with_pids(ids)
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

/// Returns `(normalized_id, pid)` pairs for the subset of `ids` that currently
/// have at least one running process.
///
/// The dock asks after every window opened or closed, on its UI thread. A
/// process snapshot with names takes about 5 ms; listing only the process ids
/// takes 0.1 ms, and just the processes new since last time are looked up.
#[must_use]
pub fn running_processes_with_pids(ids: &[String]) -> Vec<(String, u32)> {
    /// How long cached process images stay fresh before incremental re-verification.
    const TTL: Duration = Duration::from_secs(60);
    const MAX_REVERIFY_PER_CALL: usize = 12;
    static IMAGES: Mutex<Option<HashMap<u32, (Instant, String)>>> = Mutex::new(None);

    let wanted: HashSet<&str> = ids
        .iter()
        .map(String::as_str)
        .filter(|id| {
            !id.starts_with(APPS_FOLDER)
                && std::path::Path::new(id)
                    .file_name()
                    .is_some_and(|name| !name.eq_ignore_ascii_case("explorer.exe"))
        })
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let pids = process_ids();
    let now = Instant::now();
    let mut guard = IMAGES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let images = guard.get_or_insert_with(HashMap::new);
    let alive: HashSet<u32> = pids.iter().copied().collect();
    images.retain(|pid, _| alive.contains(pid));

    // Incrementally re-verify a small batch of expired entries instead of
    // wiping the entire cache at once.
    let stale_pids: Vec<u32> = images
        .iter()
        .filter(|(_, (checked, _))| now.saturating_duration_since(*checked) >= TTL)
        .take(MAX_REVERIFY_PER_CALL)
        .map(|(&pid, _)| pid)
        .collect();
    for pid in stale_pids {
        match process_image(pid) {
            Some(image) => {
                images.insert(pid, (now, normalize_id(&image)));
            }
            None => {
                images.remove(&pid);
            }
        }
    }

    let mut found = Vec::new();
    for pid in pids {
        let known = images.contains_key(&pid);
        if !known && let Some(image) = process_image(pid) {
            images.insert(pid, (now, normalize_id(&image)));
        }
        let Some((_, id)) = images.get(&pid) else {
            continue;
        };
        if !wanted.contains(id.as_str()) || found.len() >= 32 {
            continue;
        }
        // A match from memory is checked again, so a reused id never counts.
        if known && process_image(pid).is_none_or(|image| normalize_id(&image) != *id) {
            images.remove(&pid);
            continue;
        }
        found.push((id.clone(), pid));
    }
    found
}

/// The ids of all processes; empty if Windows cannot list them.
fn process_ids() -> Vec<u32> {
    use windows::Win32::System::ProcessStatus::EnumProcesses;
    let mut pids = vec![0u32; 1024];
    loop {
        let capacity = (pids.len() * size_of::<u32>()) as u32;
        let mut written = 0;
        // SAFETY: The buffer holds `capacity` bytes, and Windows writes no more.
        if unsafe { EnumProcesses(pids.as_mut_ptr(), capacity, &mut written) }.is_err() {
            return Vec::new();
        }
        // A full buffer may have left some out.
        if written < capacity {
            pids.truncate(written as usize / size_of::<u32>());
            return pids;
        }
        pids.resize(pids.len() * 2, 0);
    }
}

/// Event-driven wait handles for windowless pinned processes so idle dock waits
/// consume 0 Hz CPU until a watched process actually exits.
#[derive(Default)]
pub struct ProcessExitWatch {
    watches: Vec<WatchedProcess>,
}

struct ExitWaitTarget {
    window: isize,
    message: u32,
}

struct WatchedProcess {
    pid: u32,
    process: HANDLE,
    wait: HANDLE,
    /// Box keeps the thread-pool context address fixed until `UnregisterWaitEx` completes.
    _target: Box<ExitWaitTarget>,
}

impl Drop for WatchedProcess {
    fn drop(&mut self) {
        // SAFETY: `UnregisterWaitEx(..., INVALID_HANDLE_VALUE)` waits for any running
        // callback to finish before `_target` is freed and `process` is closed.
        unsafe {
            if !self.wait.is_invalid() {
                let _ = UnregisterWaitEx(self.wait, Some(INVALID_HANDLE_VALUE));
            }
            let _ = CloseHandle(self.process);
        }
    }
}

unsafe extern "system" fn on_watched_process_exit(
    context: *mut std::ffi::c_void,
    _timed_out: bool,
) {
    // SAFETY: `context` points at `WatchedProcess._target`, alive until `UnregisterWaitEx` returns.
    let target = unsafe { &*context.cast::<ExitWaitTarget>() };
    // SAFETY: Asynchronous post; if the dock window is closing, the call fails harmlessly.
    unsafe {
        let _ = PostMessageW(
            Some(HWND(target.window as *mut _)),
            target.message,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

impl ProcessExitWatch {
    /// Watches every PID in `pids`. Returns `true` if all PIDs are covered by
    /// kernel wait handles (`0 Hz`), or `false` if any handle could not be opened
    /// (caller can keep a slow fallback timer only in that case).
    pub fn sync(&mut self, pids: &[u32], hwnd: isize, message: u32) -> bool {
        // Keep handles whose process is still listed and still running.
        self.watches.retain(|watch| {
            pids.contains(&watch.pid)
                && unsafe { WaitForSingleObject(watch.process, 0) } == WAIT_TIMEOUT
        });
        let mut all_watched = true;
        for &pid in pids {
            if self.watches.iter().any(|watch| watch.pid == pid) {
                continue;
            }
            let Some(watch) = WatchedProcess::new(pid, hwnd, message) else {
                all_watched = false;
                continue;
            };
            self.watches.push(watch);
        }
        all_watched
    }

    pub fn clear(&mut self) {
        self.watches.clear();
    }
}

impl WatchedProcess {
    fn new(pid: u32, window: isize, message: u32) -> Option<Self> {
        // SAFETY: `process` is closed on failure or in `Drop` after `UnregisterWaitEx`.
        unsafe {
            let process = OpenProcess(PROCESS_SYNCHRONIZE, false, pid).ok()?;
            let target = Box::new(ExitWaitTarget { window, message });
            let mut wait = HANDLE::default();
            if RegisterWaitForSingleObject(
                &mut wait,
                process,
                Some(on_watched_process_exit),
                Some(std::ptr::from_ref(&*target).cast()),
                INFINITE,
                WT_EXECUTEONLYONCE,
            )
            .is_err()
            {
                let _ = CloseHandle(process);
                return None;
            }
            Some(Self {
                pid,
                process,
                wait,
                _target: target,
            })
        }
    }
}

/// Looks up a process executable name using a Toolhelp32 snapshot, which works
/// even for protected/SYSTEM elevation prompts where `OpenProcess` is denied.
fn snapshot_process_name(pid: u32) -> Option<String> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    if pid == 0 {
        return None;
    }
    // SAFETY: The snapshot handle is closed before returning.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more && entry.th32ProcessID != pid {
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        more.then(|| {
            String::from_utf16_lossy(&entry.szExeFile)
                .trim_end_matches('\0')
                .to_owned()
        })
    }
}

fn is_elevation_prompt_process(name: &str) -> bool {
    name.eq_ignore_ascii_case("consent.exe") || name.eq_ignore_ascii_case("credentialuibroker.exe")
}

/// Returns the owner PID of a Windows elevation/consent prompt window. A
/// process snapshot (about 5 ms) identifies an elevated owner whose process
/// handle is inaccessible; other windows, nearly all, never need one.
pub fn consent_window_pid(window: HWND) -> Option<u32> {
    let mut pid = 0;
    // SAFETY: The window lookup writes to a valid PID.
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut pid));
    }
    let name = match process_image(pid) {
        Some(image) => image.rsplit('\\').next()?.to_owned(),
        None => snapshot_process_name(pid)?,
    };
    is_elevation_prompt_process(&name).then_some(pid)
}

fn process_image(pid: u32) -> Option<String> {
    // SAFETY: The handle is closed before returning.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let image = crate::paths::query_process_image(process);
        let _ = CloseHandle(process);
        image
    }
}

/// How far a window's top edge (`visible`) must drop for its title bar to
/// clear `strip`, the screen strip the menu bar keeps for itself; `None` when
/// it is not under it.
fn drop_below(visible: RECT, strip: RECT) -> Option<i32> {
    let under = visible.top < strip.bottom
        && visible.bottom > strip.top
        && visible.left < strip.right
        && visible.right > strip.left;
    under.then_some(strip.bottom - visible.top)
}

/// Moves a window whose title bar sits under the menu bar's `strip` to just
/// below it, as macOS keeps windows under its menu bar. The bar's reservation
/// only places maximized windows and those Windows positions itself: an app
/// may still open one at the very top of the screen, such as Firefox popups
/// from `window.open()`, and the bar, always on top, then hid its title bar
/// and caption buttons (issue #53).
///
/// Leaves alone maximized and minimized windows, windows without a title bar
/// (full screen, borderless, popups of menus), and a window the user is
/// still dragging: it moves once they let go.
pub fn keep_below(hwnd: isize, strip: RECT) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GUI_INMOVESIZE, GUITHREADINFO, GetGUIThreadInfo, SWP_NOZORDER, WS_CAPTION, WS_CHILD,
    };
    let window = HWND(hwnd as *mut _);
    // SAFETY: Read-only queries on a window handle; on a window that is gone
    // they fail and nothing moves.
    unsafe {
        if !IsWindowVisible(window).as_bool()
            || IsIconic(window).as_bool()
            || IsZoomed(window).as_bool()
            || is_cloaked(window)
        {
            return;
        }
        let style = GetWindowLongW(window, GWL_STYLE) as u32;
        if style & WS_CAPTION.0 != WS_CAPTION.0 || style & WS_CHILD.0 != 0 {
            return;
        }
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let thread = GetWindowThreadProcessId(window, None);
        if GetGUIThreadInfo(thread, &mut gui).is_ok() && gui.flags.contains(GUI_INMOVESIZE) {
            return;
        }
    }
    let Some(visible) = visible_rect(hwnd) else {
        return;
    };
    let (Some(drop), Some((whole, _))) = (drop_below(visible, strip), screen_rect(hwnd)) else {
        return;
    };
    // SAFETY: Moves another app's window without activating it or changing
    // its size or z-order; asynchronous, so a hung app cannot block the dock.
    unsafe {
        let _ = SetWindowPos(
            window,
            None,
            whole.left,
            whole.top + drop,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
    }
}

/// Where a window that has just started minimizing was on screen, which by
/// then it no longer says itself: it is already at -32000.
///
/// Returns the whole window, invisible resize borders included (where its
/// live thumbnail goes), and the part that was visible on screen (what the
/// genie copies and flies). `last_seen` is the [`screen_rect`] taken while
/// it was not maximized, if any.
///
/// A maximized window fills its monitor's work area, plus its borders: its
/// "normal" rectangle is the smaller one it returns to when un-maximized,
/// and flying from it made the genie jump first.
#[must_use]
pub fn rect_before_minimize(hwnd: isize, last_seen: Option<RECT>) -> Option<(RECT, RECT)> {
    use windows::Win32::{
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        },
        UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi},
    };
    let window = HWND(hwnd as *mut _);
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: The structure has its size initialized and lives for the call.
    unsafe { GetWindowPlacement(window, &mut placement) }.ok()?;
    if placement.flags.0 & WPF_RESTORETOMAXIMIZED.0 == 0 {
        let rect = last_seen.or_else(|| normal_rect(hwnd))?;
        return Some((rect, rect));
    }
    // SAFETY: Read-only monitor, DPI and style queries.
    unsafe {
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let work = info.rcWork;
        // Windows maximizes a resizable window with its borders past the
        // work area's edges, so that only the window itself shows.
        let resizable = GetWindowLongW(window, GWL_STYLE) as u32 & WS_THICKFRAME.0 != 0;
        let border = if resizable {
            let dpi = GetDpiForWindow(window);
            GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi)
                + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
        } else {
            0
        };
        let whole = RECT {
            left: work.left - border,
            top: work.top - border,
            right: work.right + border,
            bottom: work.bottom + border,
        };
        Some((whole, work))
    }
}

#[must_use]
pub fn foreground_window() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

/// Recovers from a maximized Edge or Brave window covering the selected app
/// after focus has already moved away from the browser.
pub fn recover_browser_z_order(windows: &[TrackedWindow], foreground: isize) {
    recover_browser_z_order_with(windows, foreground, foreground_window);
}

fn recover_browser_z_order_with(
    windows: &[TrackedWindow],
    foreground: isize,
    read_foreground: impl Fn() -> isize,
) {
    let Some(active) = windows.iter().find(|window| window.hwnd == foreground) else {
        return;
    };
    let topmost = |hwnd: isize| {
        // SAFETY: Read-only query. Closed windows fail the geometry check.
        unsafe { GetWindowLongW(HWND(hwnd as *mut _), GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 }
    };
    let Some((active_rect, _)) = screen_rect(foreground).filter(|_| !topmost(foreground)) else {
        return;
    };
    for window in windows {
        let browser = window.hwnd;
        if window.app_id == active.app_id
            || is_cloaked(HWND(browser as *mut _))
            || !matches!(
                window.app_id.rsplit('\\').next(),
                Some("msedge.exe" | "brave.exe")
            )
            || !topmost(browser)
        {
            continue;
        }
        let hwnd = HWND(browser as *mut _);
        // SAFETY: These queries only inspect the tracked browser window.
        let unowned = unsafe { GetWindow(hwnd, GW_OWNER).is_err() };
        let Some((browser_rect, true)) = screen_rect(browser).filter(|_| unowned) else {
            continue;
        };
        if !covers(browser_rect, active_rect) {
            continue;
        }

        // Place it below the last covered peer too, so a split terminal
        // group does not end up with just the focused half visible.
        let after = windows
            .iter()
            .rev()
            .filter(|peer| peer.app_id == active.app_id && !topmost(peer.hwnd))
            .find(|peer| screen_rect(peer.hwnd).is_some_and(|(rect, _)| covers(browser_rect, rect)))
            .map_or(foreground, |peer| peer.hwnd);
        if read_foreground() != foreground {
            return;
        }
        if topmost(after) || !topmost(browser) {
            continue;
        }
        // A position after a normal window also clears the topmost flag.
        // SAFETY: Queues position changes without moving, sizing or activating either window.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND(after as *mut _)),
                0,
                0,
                0,
                0,
                SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER,
            );
        }
    }
}

/// Returns `true` if the foreground window covers the entire `screen`
/// (for example, video, presentation, or game). The desktop does not count,
/// and neither does a normally maximized window: its content still starts
/// below the title bar. Custom-frame apps may retain maximize/resize style
/// bits in full screen, so measure their content instead of those styles.
#[must_use]
pub fn foreground_is_fullscreen(screen: RECT) -> bool {
    // SAFETY: Read-only queries on the foreground window.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == GetCurrentProcessId() {
            return false;
        }
        fullscreen_owner_chain(hwnd, screen)
    }
}

fn fullscreen_owner_chain(mut hwnd: HWND, screen: RECT) -> bool {
    // A player's floating playback controls can take focus while their owner
    // stays full screen. Follow only that owner chain, never unrelated windows.
    // Expensive DWM cloak and OpenProcess checks run only when a window
    // actually fills `screen`.
    // SAFETY: Read-only queries; bound traversal even if a window changes owners.
    unsafe {
        for depth in 0..16 {
            if is_desktop(hwnd)
                || is_task_switcher(hwnd)
                || has_class_in(hwnd, &SHELL_FLYOUT_CLASSES)
            {
                return false;
            }
            if !is_menu_window(hwnd)
                && IsWindowVisible(hwnd).as_bool()
                && !IsIconic(hwnd).as_bool()
                && fills_screen(hwnd, screen)
                && !is_cloaked(hwnd)
            {
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                return !is_shell_host_pid(pid);
            }
            // If the foreground window itself is cloaked (e.g. suspended/hidden
            // shell host on sign-in), do not walk an owner chain for it.
            if depth == 0 && is_cloaked(hwnd) {
                return false;
            }
            let Ok(owner) = GetWindow(hwnd, GW_OWNER) else {
                break;
            };
            if owner.is_invalid() {
                break;
            }
            hwnd = owner;
        }
    }
    false
}

fn is_menu_window(hwnd: HWND) -> bool {
    has_class_in(hwnd, &["#32768", "Xaml_WindowedPopupClass"])
}

fn fills_screen(hwnd: HWND, screen: RECT) -> bool {
    // SAFETY: Read-only queries with stack outputs; none sends a synchronous
    // message to the app, so a hung player cannot block the dock here.
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() || !covers(rect, screen) {
            return false;
        }
        // Browsers can draw their title bar inside the client area. When
        // normally maximized they still overflow the screen by the invisible
        // resize border; full-screen content fits the monitor itself.
        if GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_MAXIMIZE.0 != 0 && rect != screen {
            return false;
        }
        if GetClientRect(hwnd, &mut rect).is_err() {
            return false;
        }
        let mut top_left = POINT {
            x: rect.left,
            y: rect.top,
        };
        let mut bottom_right = POINT {
            x: rect.right,
            y: rect.bottom,
        };
        ClientToScreen(hwnd, &mut top_left).as_bool()
            && ClientToScreen(hwnd, &mut bottom_right).as_bool()
            && covers(
                RECT {
                    left: top_left.x,
                    top: top_left.y,
                    right: bottom_right.x,
                    bottom: bottom_right.y,
                },
                screen,
            )
    }
}

/// `true` if `point` is on the minimize, maximize or close button of the
/// window under it. `screen` is the monitor the point is on.
pub fn caption_button_at(point: POINT, screen: RECT) -> bool {
    use windows::Win32::{
        Foundation::WPARAM,
        Graphics::Dwm::{DWMWA_CAPTION_BUTTON_BOUNDS, DwmGetWindowAttribute},
        UI::{
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                GA_ROOT, GetAncestor, GetWindowRect, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
                WM_NCHITTEST, WindowFromPoint,
            },
        },
    };
    const HTMINBUTTON: usize = 8;
    const HTMAXBUTTON: usize = 9;
    const HTCLOSE: usize = 20;
    const HTHELP: usize = 21;
    /// Windows' caption buttons are 46 logical pixels wide, three of them.
    const BUTTONS_WIDTH: i32 = 3 * 46;
    // SAFETY: Read-only queries; the message has a short timeout and is
    // abandoned if the window does not answer.
    unsafe {
        let window = GetAncestor(WindowFromPoint(point), GA_ROOT);
        let mut frame = RECT::default();
        if window.is_invalid() || is_desktop(window) || GetWindowRect(window, &mut frame).is_err() {
            return false;
        }
        // A maximized window's frame overflows the screen by its border, so
        // its buttons reach the screen edge: the corner pixel is "close".
        let visible_right = frame.right.min(screen.right);
        let (x, y) = (point.x - frame.left, point.y - frame.top);

        // The buttons DWM draws for standard title bars.
        let mut buttons = RECT::default();
        if DwmGetWindowAttribute(
            window,
            DWMWA_CAPTION_BUTTON_BOUNDS,
            (&raw mut buttons).cast(),
            size_of::<RECT>() as u32,
        )
        .is_ok()
            && buttons.right > buttons.left
        {
            let right = buttons.right.min(visible_right - frame.left);
            if x >= buttons.left && x <= right && y < buttons.bottom.max(1) {
                return true;
            }
        }
        // Apps that draw their own title bar (browsers, Office) answer with
        // the same hit-test codes, which Windows needs for Snap layouts.
        let position = ((point.y as u32 & 0xFFFF) << 16 | (point.x as u32 & 0xFFFF)) as isize;
        let mut hit = 0usize;
        let answered = SendMessageTimeoutW(
            window,
            WM_NCHITTEST,
            WPARAM(0),
            LPARAM(position),
            SMTO_ABORTIFHUNG,
            50,
            Some(&mut hit),
        );
        if answered.0 != 0 && matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE | HTHELP) {
            return true;
        }
        // Some draw them in web content and answer "client area" (Electron
        // apps). Every Windows app keeps them in the top-right corner, so a
        // window touching the top edge keeps that corner free of the bar.
        let width = BUTTONS_WIDTH * GetDpiForWindow(window).max(96) as i32 / 96;
        frame.top >= screen.top - 16 && point.x >= visible_right - width
    }
}

fn has_class_in(hwnd: HWND, targets: &[&str]) -> bool {
    let mut buffer = [0u16; 128];
    // SAFETY: `buffer` lives through `GetClassNameW` and `len <= buffer.len()`.
    let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
    if len <= 0 {
        return false;
    }
    let slice = &buffer[..len as usize];
    targets.iter().any(|target| {
        target.len() == slice.len() && target.encode_utf16().eq(slice.iter().copied())
    })
}

/// The Alt+Tab switcher (and, on Windows 11, Task View and Snap Assist,
/// which share its window class). It covers the screen but is not a
/// full-screen app.
pub fn is_task_switcher(hwnd: HWND) -> bool {
    has_class_in(
        hwnd,
        &["XamlExplorerHostIslandWindow", "MultitaskingViewFrame"],
    )
}

/// Executables of the shell's own surfaces: quick settings, the notification
/// center, Start, Search and the touch keyboard.
const SHELL_HOSTS: [&str; 6] = [
    "shellhost.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "searchhost.exe",
    "searchapp.exe",
    "textinputhost.exe",
];

/// Window classes of shell flyouts, whichever process draws them.
const SHELL_FLYOUT_CLASSES: [&str; 5] = [
    "ControlCenterWindow",
    "TopLevelWindowForOverflowXamlIsland",
    "NotifyIconOverflowWindow",
    "XamlWindow",
    "Xaml_WindowedPopupClass",
];

fn is_shell_host_pid(pid: u32) -> bool {
    process_image(pid).is_some_and(|image| is_shell_host_image(&image))
}

fn is_shell_host_image(image: &str) -> bool {
    let name = image.rsplit(['\\', '/']).next().unwrap_or(image);
    SHELL_HOSTS
        .iter()
        .any(|host| name.eq_ignore_ascii_case(host))
}

/// A window that is briefly in front while Windows switches between two
/// others (Alt+Tab passes through it), never the user's choice.
pub fn is_switch_transient(hwnd: HWND) -> bool {
    is_task_switcher(hwnd) || has_class_in(hwnd, &["ForegroundStaging"])
}

/// The task switcher in front: `Some(true)` once on screen, `Some(false)`
/// while it is still appearing (it comes to the front some 50 ms before it
/// shows) or after it closed, `None` when another window is in front.
pub fn task_switcher_state() -> Option<bool> {
    // SAFETY: Read-only queries on the foreground window.
    unsafe {
        let front = GetForegroundWindow();
        is_task_switcher(front).then(|| IsWindowVisible(front).as_bool())
    }
}

/// Hidden by the system although "visible": on another virtual desktop, or
/// a suspended Store app.
pub(crate) fn is_cloaked(hwnd: HWND) -> bool {
    cloak_state(hwnd) != 0
}

fn cloak_state(hwnd: HWND) -> u32 {
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a valid 4-byte output.
    unsafe {
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        );
    }
    cloaked
}

fn workspace_cloak_allowed(cloaked: u32, show_other_workspaces: bool) -> bool {
    // Do not expose suspended Store apps or owner-cloaked helper windows,
    // including mixed flags. Windows desktops and tiling WMs share SHELL.
    cloaked == 0 || (show_other_workspaces && cloaked == DWM_CLOAKED_SHELL)
}

/// The desktop and the (hidden) taskbars: shell windows, not apps.
pub fn is_desktop(hwnd: HWND) -> bool {
    has_class_in(
        hwnd,
        &[
            "Progman",
            "WorkerW",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
        ],
    )
}

fn covers(window: RECT, screen: RECT) -> bool {
    window.left <= screen.left
        && window.top <= screen.top
        && window.right >= screen.right
        && window.bottom >= screen.bottom
}

/// Fast visibility/style filter without DWM cloak IPC, used both by window
/// enumeration and `EVENT_OBJECT_SHOW` filtering.
#[must_use]
pub fn could_be_app_window(hwnd: HWND) -> bool {
    // SAFETY: Read-only queries; calls on a destroyed `hwnd` have no effect.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || is_desktop(hwnd) {
            return false;
        }
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let has =
            |flag: windows::Win32::UI::WindowsAndMessaging::WINDOW_EX_STYLE| style & flag.0 != 0;
        if has(WS_EX_TOOLWINDOW) {
            return false;
        }
        let owner = GetWindow(hwnd, GW_OWNER).ok().filter(|o| !o.is_invalid());
        let visible_owner = owner.is_some_and(|o| IsWindowVisible(o).as_bool());
        if (visible_owner || has(WS_EX_NOACTIVATE)) && !has(WS_EX_APPWINDOW) {
            return false;
        }
        if GetWindowTextLengthW(hwnd) == 0 && !has(WS_EX_APPWINDOW) {
            let regular = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let framed = regular & (WS_CAPTION.0 | WS_THICKFRAME.0 | WS_SYSMENU.0) != 0;
            if owner.is_some() || has(WS_EX_NOACTIVATE) || !framed {
                return false;
            }
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        pid != GetCurrentProcessId()
    }
}

fn is_app_window(hwnd: HWND, show_other_workspaces: bool) -> bool {
    if !could_be_app_window(hwnd) {
        return false;
    }
    let cloaked = cloak_state(hwnd);
    // SAFETY: Read-only minimized query on a live window.
    if unsafe { IsIconic(hwnd).as_bool() } {
        show_other_workspaces || (cloaked & DWM_CLOAKED_SHELL == 0)
    } else {
        workspace_cloak_allowed(cloaked, show_other_workspaces)
    }
}

fn app_id(hwnd: HWND) -> Option<String> {
    if has_class_in(hwnd, &[FRAME_HOST_CLASS]) {
        return window_aumid(hwnd)
            .map(|aumid| format!("{APPS_FOLDER}{aumid}"))
            .or_else(|| hosted_uwp_app_id(hwnd));
    }

    // SAFETY: The process handle is closed before leaving the block, and the
    // buffers have the declared lengths.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        process_app_id(pid, Some(hwnd))
    }
}

fn hosted_uwp_app_id(frame: HWND) -> Option<String> {
    struct Search {
        frame_pid: u32,
        core: Vec<(HWND, u32)>,
        others: Vec<(HWND, u32)>,
    }
    unsafe extern "system" fn find_children(hwnd: HWND, state: LPARAM) -> BOOL {
        // SAFETY: `state` points to `Search` on the caller's stack for the
        // duration of `EnumChildWindows`.
        let search = unsafe { &mut *(state.0 as *mut Search) };
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid != 0 && pid != search.frame_pid {
            if has_class_in(hwnd, &["Windows.UI.Core.CoreWindow"]) {
                search.core.push((hwnd, pid));
            } else {
                search.others.push((hwnd, pid));
            }
        }
        true.into()
    }
    let mut frame_pid = 0u32;
    // SAFETY: Read-only thread/process query and synchronous child enumeration.
    unsafe { GetWindowThreadProcessId(frame, Some(&mut frame_pid)) };
    let mut search = Search {
        frame_pid,
        core: Vec::new(),
        others: Vec::new(),
    };
    unsafe {
        let _ = EnumChildWindows(
            Some(frame),
            Some(find_children),
            LPARAM(&raw mut search as isize),
        );
    }
    for (child_hwnd, child_pid) in search.core.into_iter().chain(search.others) {
        if let Some(id) = process_app_id(child_pid, Some(child_hwnd)) {
            return Some(id);
        }
    }
    None
}

fn process_app_id(pid: u32, hwnd: Option<HWND>) -> Option<String> {
    // SAFETY: The process handle is closed before leaving the block.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return hwnd
                .and_then(window_aumid)
                .map(|aumid| format!("{APPS_FOLDER}{aumid}"))
                .or_else(|| {
                    let name = snapshot_process_name(pid)?;
                    if is_elevation_prompt_process(&name) {
                        let root = std::env::var("SystemRoot")
                            .unwrap_or_else(|_| r"C:\Windows".to_owned());
                        Some(normalize_id(&format!(r"{root}\System32\{name}")))
                    } else {
                        Some(normalize_id(&name))
                    }
                });
        };

        let id = if let Some(aumid) = crate::paths::query_process_aumid(process) {
            Some(format!("{APPS_FOLDER}{aumid}"))
        } else {
            crate::paths::query_process_image(process).map(|image| {
                // A program whose windows belong to a host that is no .exe
                // (LibreOffice's soffice.bin) has no icon or name of its own
                // there; its windows say which app they are (Calc, Writer),
                // and the taskbar shows that app.
                let win_aumid = hwnd.and_then(window_aumid);
                if is_program(&image) {
                    if let Some(relaunch) = hwnd.and_then(window_relaunch_program) {
                        return relaunch;
                    }
                    if let Some(canonical) = canonical_program_path(&image) {
                        return canonical;
                    }
                    // A program's window may also belong to another app it
                    // runs: a web app in a browser, which the taskbar shows
                    // on its own.
                    win_aumid
                        .filter(|aumid| crate::pins::is_separate_app(aumid, &image))
                        .map_or_else(
                            || normalize_id(&image),
                            |aumid| format!("{APPS_FOLDER}{aumid}"),
                        )
                } else {
                    win_aumid.map_or_else(
                        || normalize_id(&image),
                        |aumid| format!("{APPS_FOLDER}{aumid}"),
                    )
                }
            })
        };
        let _ = CloseHandle(process);
        id
    }
}

/// `true` for the path of a Windows shortcut (`.lnk`).
#[must_use]
pub fn is_shortcut(id: &str) -> bool {
    id.len() > 4 && id[id.len() - 4..].eq_ignore_ascii_case(".lnk")
}

/// `true` for the path of a program (`.exe`).
#[must_use]
pub fn is_program(path: &str) -> bool {
    path.len() > 4
        && path
            .get(path.len() - 4..)
            .is_some_and(|extension| extension.eq_ignore_ascii_case(".exe"))
}

/// The class of the window in front, to tell in the log what was there.
pub fn foreground_class() -> String {
    // SAFETY: Reads the foreground window handle.
    class_name(unsafe { GetForegroundWindow() })
}

fn class_name(hwnd: HWND) -> String {
    let mut buffer = [0u16; 128];
    // SAFETY: The buffer remains alive during the call, which returns the number of characters written.
    let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

fn window_aumid(hwnd: HWND) -> Option<String> {
    // SAFETY: COM calls use pointers that remain valid for the duration of each call.
    let value = unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        store.GetValue(&PKEY_AppUserModel_ID).ok()?
    };
    let aumid = value.to_string();
    (!aumid.is_empty()).then_some(aumid)
}

fn parse_relaunch_exe(command: &str) -> Option<&str> {
    let trimmed = command.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split_once('"')?.0
    } else {
        let lower = trimmed.to_ascii_lowercase();
        if let Some(pos) = lower.find(".exe") {
            let end = pos + 4;
            let after = trimmed.as_bytes().get(end);
            if after.is_none_or(|b| b.is_ascii_whitespace()) {
                &trimmed[..end]
            } else {
                trimmed.split_whitespace().next()?
            }
        } else {
            trimmed.split_whitespace().next()?
        }
    };
    (!candidate.is_empty() && is_program(candidate)).then_some(candidate)
}

fn window_relaunch_program(hwnd: HWND) -> Option<String> {
    // SAFETY: COM calls use pointers that remain valid for the duration of each call.
    let value = unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        store.GetValue(&PKEY_AppUserModel_RelaunchCommand).ok()?
    };
    let command = value.to_string();
    let exe = parse_relaunch_exe(&command)?;
    std::path::Path::new(exe)
        .is_file()
        .then(|| normalize_id(exe))
}

/// Maps helper executables whose windows belong to a parent launcher in an
/// ancestor directory (such as `steamwebhelper.exe` -> `steam.exe`) to that
/// parent executable's normalized id.
#[must_use]
pub fn canonical_program_path(path: &str) -> Option<String> {
    let p = std::path::Path::new(path);
    let file_name = p.file_name()?.to_str()?;
    if !file_name.eq_ignore_ascii_case("steamwebhelper.exe") {
        return None;
    }
    let mut dir = p.parent()?;
    for _ in 0..4 {
        let candidate = dir.join("steam.exe");
        if candidate.is_file() {
            return Some(normalize_id(&candidate.to_string_lossy()));
        }
        dir = dir.parent()?;
    }
    None
}

/// Requests a window to close gracefully by posting `WM_CLOSE`.
/// Returns `true` if the message was successfully posted.
///
/// Never terminates the process; the application can prompt the user to save changes.
pub fn request_close_window(hwnd: isize) -> bool {
    let hwnd = HWND(hwnd as *mut _);
    // SAFETY: Read-only window validation and posting WM_CLOSE message.
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_hosts_are_recognized_by_executable_name() {
        assert!(is_shell_host_image(r"C:\Windows\System32\ShellHost.exe"));
        assert!(is_shell_host_image(
            r"C:\Windows\SystemApps\ShellExperienceHost_cw5n1h2txyewy\ShellExperienceHost.exe"
        ));
        assert!(!is_shell_host_image(
            r"C:\Program Files\VideoLAN\VLC\vlc.exe"
        ));
        assert!(!is_shell_host_image(r"C:\Games\NotShellHost.exe"));
    }

    #[test]
    fn a_running_program_is_found_by_its_full_path() -> std::io::Result<()> {
        let this = normalize_id(&std::env::current_exe()?.to_string_lossy());
        assert!(is_running(&this));
        // Same file name, another folder: not the same program.
        let elsewhere = format!(
            "c:\\no-such-folder\\{}",
            this.rsplit('\\').next().unwrap_or_default()
        );
        assert!(!is_running(&elsewhere));
        assert!(!is_running(
            "shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
        ));
        let missing = "c:\\no-such-folder\\navalia-missing.exe".to_owned();
        let active = running_processes(&[this.clone(), this.clone(), missing]);
        assert_eq!(active, vec![this.clone()]);
        let with_pids = running_processes_with_pids(std::slice::from_ref(&this));
        assert_eq!(with_pids.len(), 1);
        assert_eq!(with_pids[0].0, this);
        assert_ne!(with_pids[0].1, 0);
        Ok(())
    }

    #[test]
    fn only_windows_under_the_menu_bar_drop_below_it() {
        let rect = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        let bar = rect(0, 0, 1920, 35);
        // A popup opened at the top of the screen (issue #53).
        assert_eq!(drop_below(rect(300, 0, 900, 700), bar), Some(35));
        // Partly under it, or above the screen.
        assert_eq!(drop_below(rect(300, 20, 900, 700), bar), Some(15));
        assert_eq!(drop_below(rect(300, -40, 900, 700), bar), Some(75));
        // Already below the bar, touching it, or on another monitor.
        assert_eq!(drop_below(rect(300, 35, 900, 700), bar), None);
        assert_eq!(drop_below(rect(300, 200, 900, 700), bar), None);
        assert_eq!(drop_below(rect(2000, 0, 2600, 700), bar), None);
    }

    #[test]
    fn workspace_cloaking_is_opt_in_without_exposing_app_or_inherited_cloaks() {
        use windows::Win32::Graphics::Dwm::{DWM_CLOAKED_APP, DWM_CLOAKED_INHERITED};

        assert!(workspace_cloak_allowed(0, false));
        assert!(workspace_cloak_allowed(0, true));
        assert!(!workspace_cloak_allowed(DWM_CLOAKED_SHELL, false));
        assert!(workspace_cloak_allowed(DWM_CLOAKED_SHELL, true));
        for flags in [
            DWM_CLOAKED_APP,
            DWM_CLOAKED_INHERITED,
            DWM_CLOAKED_SHELL | DWM_CLOAKED_APP,
            DWM_CLOAKED_SHELL | DWM_CLOAKED_INHERITED,
            8,
        ] {
            assert!(!workspace_cloak_allowed(flags, false), "flags={flags}");
            assert!(!workspace_cloak_allowed(flags, true), "flags={flags}");
        }
    }

    #[test]
    fn fullscreen_geometry_should_follow_content_instead_of_maximized_style()
    -> windows::core::Result<()> {
        use windows::{
            Win32::{
                Foundation::LRESULT,
                System::LibraryLoader::GetModuleHandleW,
                UI::WindowsAndMessaging::{
                    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW,
                    SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SetWindowLongW, ShowWindow,
                    UnregisterClassW, WM_NCCALCSIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_POPUP,
                },
            },
            core::w,
        };

        // Qt and other custom-frame apps can retain resize/maximize styles
        // while returning the whole window as client area in full-screen mode.
        unsafe extern "system" fn frameless(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            if msg == WM_NCCALCSIZE {
                LRESULT(0)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, w, l) }
            }
        }
        struct Fixture(HWND);
        impl Drop for Fixture {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let class = w!("NavaliaFullscreenGeometryTest");
        // Small virtual displays avoid Windows' maximum tracking-size limit
        // on test machines with smaller monitors or different DPI settings.
        const SCREEN: RECT = RECT {
            left: 0,
            top: 0,
            right: 800,
            bottom: 600,
        };
        // The test's windows stay hidden, never taking focus from the user.
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let registered = RegisterClassW(&WNDCLASSW {
                hInstance: instance.into(),
                lpszClassName: class,
                lpfnWndProc: Some(frameless),
                ..Default::default()
            });
            assert_ne!(registered, 0);
            let run = || -> windows::core::Result<()> {
                for screen in [
                    SCREEN,
                    RECT {
                        left: -800,
                        right: 0,
                        ..SCREEN
                    },
                ] {
                    for style in [WS_POPUP, WS_POPUP | WS_THICKFRAME | WS_MAXIMIZE] {
                        let window = Fixture(CreateWindowExW(
                            Default::default(),
                            class,
                            w!("Fullscreen fixture"),
                            style & !WS_MAXIMIZE,
                            screen.left,
                            screen.top,
                            800,
                            600,
                            None,
                            None,
                            Some(instance.into()),
                            None,
                        )?);
                        SetWindowPos(
                            window.0,
                            None,
                            screen.left,
                            screen.top,
                            800,
                            600,
                            SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                        )?;
                        // Preserve the requested full-screen geometry rather than
                        // letting Windows maximize it to this machine's work area.
                        SetWindowLongW(window.0, GWL_STYLE, style.0 as i32);
                        let mut actual = RECT::default();
                        let mut content = RECT::default();
                        let mut origin = POINT::default();
                        GetWindowRect(window.0, &mut actual)?;
                        GetClientRect(window.0, &mut content)?;
                        let _ = ClientToScreen(window.0, &mut origin);
                        assert!(
                            fills_screen(window.0, screen),
                            "full-screen content, style {style:?}, window {actual:?}, client {content:?}, origin {origin:?}, screen {screen:?}"
                        );
                        assert!(
                            !fills_screen(
                                window.0,
                                RECT {
                                    left: screen.right,
                                    right: screen.right + 800,
                                    ..screen
                                }
                            ),
                            "a different display must stay usable"
                        );
                        SetWindowLongW(window.0, GWL_STYLE, (style & !WS_MAXIMIZE).0 as i32);
                        SetWindowPos(
                            window.0,
                            None,
                            screen.left,
                            screen.top,
                            400,
                            300,
                            SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                        )?;
                        SetWindowLongW(window.0, GWL_STYLE, style.0 as i32);
                        assert!(
                            !fills_screen(window.0, screen),
                            "leaving full screen must restore the dock"
                        );
                        if style.0 & WS_MAXIMIZE.0 != 0 {
                            SetWindowLongW(window.0, GWL_STYLE, (style & !WS_MAXIMIZE).0 as i32);
                            SetWindowPos(
                                window.0,
                                None,
                                screen.left - 8,
                                screen.top - 8,
                                816,
                                616,
                                SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                            )?;
                            SetWindowLongW(window.0, GWL_STYLE, style.0 as i32);
                            assert!(
                                !fills_screen(window.0, screen),
                                "a normally maximized custom-frame browser must keep the dock available"
                            );
                        }
                    }
                    let captioned = Fixture(CreateWindowExW(
                        Default::default(),
                        w!("STATIC"),
                        w!("Captioned fixture"),
                        WS_OVERLAPPEDWINDOW,
                        screen.left,
                        screen.top,
                        800,
                        600,
                        None,
                        None,
                        Some(instance.into()),
                        None,
                    )?);
                    assert!(
                        !fills_screen(captioned.0, screen),
                        "a captioned screen-sized window is not full screen"
                    );
                }
                // Off-screen, non-activating fixtures exercise actual Win32
                // ownership and visibility without covering the user's apps.
                let screen = RECT {
                    left: -16000,
                    top: -16000,
                    right: -15200,
                    bottom: -15400,
                };
                let owner = Fixture(CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    class,
                    w!("Fullscreen owner"),
                    WS_POPUP,
                    screen.left,
                    screen.top,
                    800,
                    600,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )?);
                let controls = Fixture(CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    class,
                    w!("Playback controls"),
                    WS_POPUP,
                    screen.left,
                    screen.bottom - 50,
                    300,
                    50,
                    Some(owner.0),
                    None,
                    Some(instance.into()),
                    None,
                )?);
                let _ = ShowWindow(owner.0, SW_SHOWNOACTIVATE);
                let _ = ShowWindow(controls.0, SW_SHOWNOACTIVATE);
                assert!(
                    fullscreen_owner_chain(controls.0, screen),
                    "playback controls must preserve their owner's fullscreen state"
                );
                SetWindowPos(
                    owner.0,
                    None,
                    screen.left,
                    screen.top,
                    400,
                    300,
                    SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                )?;
                assert!(
                    !fullscreen_owner_chain(controls.0, screen),
                    "leaving fullscreen must clear the owned controls too"
                );
                Ok(())
            };
            let result = run();
            let _ = UnregisterClassW(class, Some(instance.into()));
            result
        }
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop; only moves test windows"]
    fn blocking_browser_should_move_behind_both_windows_of_the_selected_app()
    -> windows::core::Result<()> {
        use windows::{
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, GW_HWNDNEXT, HWND_TOP, SW_SHOWNOACTIVATE,
                SetWindowLongW, ShowWindow, WS_EX_TOPMOST, WS_POPUP,
            },
            core::w,
        };

        struct Fixture(HWND);
        impl Drop for Fixture {
            fn drop(&mut self) {
                // SAFETY: The test owns this window for its entire lifetime.
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let create = |x, width, browser: bool| unsafe {
            let ex = if browser {
                WS_EX_NOACTIVATE | WS_EX_TOPMOST
            } else {
                WS_EX_NOACTIVATE
            };
            let window = Fixture(CreateWindowExW(
                ex,
                w!("STATIC"),
                w!("Navalia browser ordering test"),
                WS_POPUP,
                x,
                100,
                width,
                160,
                None,
                None,
                None,
                None,
            )?);
            let _ = ShowWindow(window.0, SW_SHOWNOACTIVATE);
            if browser {
                // Mark the fixture maximized without activating it or moving
                // it out of the test's controlled geometry.
                SetWindowLongW(window.0, GWL_STYLE, (WS_POPUP | WS_MAXIMIZE).0 as i32);
            }
            windows::core::Result::Ok(window)
        };
        let left = create(100, 180, false)?;
        let right = create(280, 180, false)?;
        let browser = create(80, 400, true)?;
        let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
        unsafe {
            SetWindowPos(right.0, Some(HWND_TOP), 0, 0, 0, 0, flags)?;
            assert!(IsZoomed(browser.0).as_bool());
            assert!(GetWindowLongW(browser.0, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0);
        }
        let windows = [
            (&browser, "c:\\browser\\msedge.exe"),
            (&right, "terminal"),
            (&left, "terminal"),
        ]
        .map(|(window, id)| TrackedWindow {
            hwnd: window.0.0 as isize,
            app_id: id.into(),
            minimized: false,
        });
        let foreground = right.0.0 as isize;
        recover_browser_z_order_with(&windows, foreground, || left.0.0 as isize);
        assert!(unsafe { GetWindowLongW(browser.0, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 });
        recover_browser_z_order_with(&windows, foreground, || foreground);
        assert_eq!(unsafe { GetWindow(left.0, GW_HWNDNEXT)? }, browser.0);
        assert_eq!(
            unsafe { GetWindowLongW(browser.0, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 },
            0
        );
        Ok(())
    }

    const SCREEN: RECT = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };

    #[test]
    fn covers_should_accept_window_exactly_the_size_of_the_screen() {
        assert!(covers(SCREEN, SCREEN));
    }

    #[test]
    fn covers_should_reject_maximized_window_above_the_dock() {
        // A maximized window extends a few pixels beyond the sides and top, but
        // ends above the strip reserved by the dock.
        let maximized = RECT {
            left: -8,
            top: -8,
            right: 1928,
            bottom: 985,
        };
        assert!(!covers(maximized, SCREEN));
    }

    #[test]
    fn normalize_id_should_lowercase_executable_paths() {
        assert_eq!(
            normalize_id("C:\\Windows\\Explorer.EXE"),
            "c:\\windows\\explorer.exe"
        );
    }

    #[test]
    fn is_program_should_accept_only_exe_files() {
        assert!(is_program(r"C:\Program Files\App\App.EXE"));
        assert!(!is_program(
            r"C:\Program Files\LibreOffice\program\soffice.bin"
        ));
        assert!(!is_program(".exe"));
        // A name ending inside a multi-byte character is no program, never a panic.
        assert!(!is_program(r"C:\app\x€ab"));
    }

    #[test]
    fn normalize_id_should_keep_packaged_app_ids_untouched() {
        let id = "shell:AppsFolder\\Microsoft.WindowsTerminal_8wekyb3d8bbwe!App";
        assert_eq!(normalize_id(id), id);
    }

    #[test]
    fn parse_relaunch_exe_handles_quoted_unquoted_and_non_exe() {
        assert_eq!(
            parse_relaunch_exe(r#""C:\Program Files (x86)\Steam\steam.exe" -silent"#),
            Some(r"C:\Program Files (x86)\Steam\steam.exe")
        );
        assert_eq!(
            parse_relaunch_exe(r#""C:\Apps\MyApp.EXE""#),
            Some(r"C:\Apps\MyApp.EXE")
        );
        assert_eq!(
            parse_relaunch_exe(r"C:\Tools\app.exe --flag"),
            Some(r"C:\Tools\app.exe")
        );
        assert_eq!(
            parse_relaunch_exe(r"C:\Program Files (x86)\Steam\steam.exe -silent"),
            Some(r"C:\Program Files (x86)\Steam\steam.exe")
        );
        assert_eq!(parse_relaunch_exe(r"C:\Tools\script.bat --flag"), None);
        assert_eq!(parse_relaunch_exe("   "), None);
    }

    #[test]
    fn canonical_program_path_maps_steamwebhelper_to_parent_steam_exe() -> std::io::Result<()> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root =
            std::env::temp_dir().join(format!("navalia-steam-test-{}-{stamp}", std::process::id()));
        let helper_dir = root.join(r"bin\cef\cef.win64");
        std::fs::create_dir_all(&helper_dir)?;
        let steam_exe = root.join("steam.exe");
        let helper_exe = helper_dir.join("steamwebhelper.exe");
        std::fs::write(&steam_exe, b"")?;
        std::fs::write(&helper_exe, b"")?;

        let expected = normalize_id(&steam_exe.to_string_lossy());
        let got = canonical_program_path(&helper_exe.to_string_lossy());
        let unrelated = canonical_program_path(&steam_exe.to_string_lossy());
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(got.as_deref(), Some(expected.as_str()));
        assert_eq!(unrelated, None);
        Ok(())
    }

    #[test]
    fn desktop_owned_popup_is_not_treated_as_fullscreen() -> windows::core::Result<()> {
        use windows::{
            Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, GetShellWindow, SW_SHOWNOACTIVATE, ShowWindow,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
            },
            core::w,
        };
        let shell = unsafe { GetShellWindow() };
        if !shell.is_invalid() {
            assert!(is_desktop(shell));
            assert!(!fullscreen_owner_chain(shell, SCREEN));
            let popup = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    w!("Navalia desktop popup test"),
                    WS_POPUP,
                    -16000,
                    -16000,
                    1920,
                    1080,
                    Some(shell),
                    None,
                    None,
                    None,
                )?
            };
            unsafe {
                let _ = ShowWindow(popup, SW_SHOWNOACTIVATE);
            }
            let result = fullscreen_owner_chain(popup, SCREEN);
            unsafe {
                let _ = DestroyWindow(popup);
            }
            assert!(
                !result,
                "a popup owned by the desktop must never be treated as fullscreen"
            );
        }
        Ok(())
    }
}
