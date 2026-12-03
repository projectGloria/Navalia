//! Quits an app from its tray icon, the way Windows quits it when the PC shuts
//! down: each of its windows is asked whether it can end, then told to, and a
//! process that stays is ended. Closing the windows instead would only hide
//! most tray apps, and their own Quit item has no common name or place.
//!
//! An app that answers "no" (it has unsaved work) keeps running.

use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{Mutex, PoisonError},
};

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_TIMEOUT, GetLastError, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WPARAM,
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{
                IsProcessCritical, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
            },
        },
        UI::{
            Shell::{NIF_GUID, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW},
            WindowsAndMessaging::{
                EnumWindows, GetShellWindow, IsHungAppWindow, IsWindowVisible, SMTO_ABORTIFHUNG,
                SendMessageTimeoutW, WM_ENDSESSION, WM_QUERYENDSESSION,
            },
        },
    },
    core::{BOOL, GUID},
};

use crate::{
    end_task::{protected_pid, shared_host, window_pid},
    overflow::{self, OverflowIcon, same_tip},
    tray::{IconKey, TrayIcon},
};

/// Only this app ends, not the session.
const ENDSESSION_CLOSEAPP: isize = 1;
/// An app may save its work, or ask its user something, before it answers.
const ANSWER_TIMEOUT_MS: u32 = 5_000;
const EXIT_TIMEOUT_MS: u32 = 2_000;

/// An app that can be quit. It holds on to the process itself, so one that ends
/// meanwhile is never mistaken for another with its old number.
pub struct Quit {
    pid: u32,
    process: OwnedHandle,
    icon: Icon,
}

enum Icon {
    Own(TrayIcon),
    /// The tooltip, and the program's lowercase path.
    Explorers(String, String),
}

/// Explorer's icons whose app was quit here.
static QUIT: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// The processes running now.
pub struct Running(Vec<Process>);

#[derive(Clone)]
struct Process {
    pid: u32,
    parent: u32,
    /// Lowercase file name.
    program: String,
}

impl Running {
    #[must_use]
    pub fn now() -> Self {
        let mut processes = Vec::new();
        // SAFETY: The entry has its size set; the snapshot is closed below.
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return Self(processes);
            };
            let mut entry = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
            while more {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&unit| unit == 0)
                    .unwrap_or(entry.szExeFile.len());
                processes.push(Process {
                    pid: entry.th32ProcessID,
                    parent: entry.th32ParentProcessID,
                    program: String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase(),
                });
                more = Process32NextW(snapshot, &mut entry).is_ok();
            }
            let _ = CloseHandle(snapshot);
        }
        Self(processes)
    }

    /// Whether the app that showed `icon` is known to have ended: Explorer
    /// keeps the icon until the pointer passes over it.
    #[must_use]
    pub fn left_behind(&self, icon: &OverflowIcon) -> bool {
        let mut quit = QUIT.lock().unwrap_or_else(PoisonError::into_inner);
        quit.retain(|(_, image)| !self.runs(image));
        if quit.iter().any(|(name, _)| same_tip(name, &icon.name)) {
            return true;
        }
        !self.0.is_empty()
            && !icon.programs.is_empty()
            && !icon
                .programs
                .iter()
                .any(|program| self.0.iter().any(|process| process.program == *program))
    }
}

impl Running {
    fn runs(&self, image: &str) -> bool {
        self.0.iter().any(|process| {
            image.ends_with(&format!(r"\{}", process.program))
                && image_of(process.pid).is_some_and(|other| other.to_lowercase() == image)
        })
    }
}

/// Whether a tooltip ("Windows Security - Actions recommended.") begins with
/// the name its program gives itself ("Windows Security notification icon").
fn names_program(tip: &str, description: &str) -> bool {
    let tip = tip.lines().next().unwrap_or_default();
    let name = tip.split(" - ").next().unwrap_or_default().to_lowercase();
    let description = description.to_lowercase();
    let mut words = description.split_whitespace();
    !name.trim().is_empty()
        && name
            .split_whitespace()
            .all(|word| words.next() == Some(word))
}

/// The processes not started by another of them: the rest end with those.
fn roots(processes: &[Process]) -> Vec<u32> {
    processes
        .iter()
        .filter(|process| {
            !processes
                .iter()
                .any(|other| other.pid == process.parent && other.pid != process.pid)
        })
        .map(|process| process.pid)
        .collect()
}

/// Whether `image` is the program Windows remembers as `path`, whose first
/// folder may be a known-folder GUID.
fn is_program(image: &str, path: &str) -> bool {
    let tail = match path.split_once('}') {
        Some((folder, tail)) if folder.starts_with('{') => tail,
        _ => path,
    };
    !tail.is_empty() && image.to_lowercase().ends_with(&tail.to_lowercase())
}

fn session(pid: u32) -> Option<u32> {
    let mut session = 0;
    // SAFETY: `session` is a valid out parameter.
    unsafe { ProcessIdToSessionId(pid, &mut session) }.ok()?;
    Some(session)
}

fn image_of(pid: u32) -> Option<String> {
    // SAFETY: Opened only to read its image name; the guard closes it.
    let process = unsafe {
        let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        OwnedHandle::from_raw_handle(raw.0)
    };
    crate::paths::query_process_image(HANDLE(process.as_raw_handle()))
}

impl Quit {
    fn new(pid: u32, icon: Icon) -> Option<Self> {
        Some(Self {
            pid,
            process: open(pid)?,
            icon,
        })
    }

    /// The app that registered `icon`. `None` if it may not be ended.
    #[must_use]
    pub fn own(icon: &TrayIcon) -> Option<Self> {
        Self::new(icon.owner_pid, Icon::Own(icon.clone()))
    }

    /// The app of an icon only Explorer knows. `None` as well when it is not
    /// certain which app that is.
    #[must_use]
    pub fn explorers(icon: &OverflowIcon, running: &Running) -> Option<Self> {
        if icon.pid != 0 {
            let image = image_of(icon.pid)?.to_lowercase();
            return Self::new(icon.pid, Icon::Explorers(icon.name.clone(), image));
        }
        let unnamed = icon.paths.is_empty();
        let paths = if unnamed {
            overflow::programs_without_tip()
        } else {
            icon.paths.clone()
        };
        let here = session(std::process::id());
        let mut images: Vec<String> = Vec::new();
        let mut found = Vec::new();
        for process in &running.0 {
            let remembered = paths.iter().any(|path| {
                path.to_lowercase()
                    .ends_with(&format!(r"\{}", process.program))
            });
            // Windows tells nothing about a process out of reach. The icon may
            // be its own, so then none of the others is taken for it.
            if !remembered || session(process.pid).is_some_and(|session| Some(session) != here) {
                continue;
            }
            let Some(image) = image_of(process.pid) else {
                if unnamed {
                    continue;
                }
                return None;
            };
            if paths.iter().any(|path| is_program(&image, path))
                && (!unnamed
                    || crate::names::file_description(&image)
                        .is_some_and(|description| names_program(&icon.name, &description)))
            {
                let image = image.to_lowercase();
                if !images.contains(&image) {
                    images.push(image);
                }
                found.push(process.clone());
            }
        }
        // Run twice, as AutoHotkey is for two scripts, it may be either.
        let roots = roots(&found);
        let ([image], [pid]) = (images.as_slice(), roots.as_slice()) else {
            return None;
        };
        Self::new(*pid, Icon::Explorers(icon.name.clone(), image.clone()))
    }

    /// Whether the two end the same process.
    #[must_use]
    pub fn same_app(&self, other: &Self) -> bool {
        self.pid == other.pid
    }

    /// Quits the app. `false` if it keeps running, by its own choice or not.
    /// Waits for it: never use this on the UI thread.
    #[must_use]
    pub fn run(self) -> bool {
        let process = HANDLE(self.process.as_raw_handle());
        // SAFETY: The handle is open, with the right to wait.
        let ended = || unsafe { WaitForSingleObject(process, EXIT_TIMEOUT_MS) } == WAIT_OBJECT_0;
        let windows = self.windows();
        // As at shutdown, an app with nothing on the screen has no say.
        // SAFETY: Read-only check.
        let has_say = windows
            .iter()
            .any(|&window| unsafe { IsWindowVisible(window) }.as_bool());
        for (index, &window) in windows.iter().enumerate() {
            if !ask(window, WM_QUERYENDSESSION, 0) && has_say {
                // Some apps close at the question itself, and the windows they
                // are taking down then answer nothing, which reads as a "no".
                if ended() {
                    self.forget_icon();
                    return true;
                }
                for &window in &windows[..=index] {
                    ask(window, WM_ENDSESSION, 0);
                }
                crate::log::line("tray quit: the app refused");
                return false;
            }
        }
        for window in windows {
            ask(window, WM_ENDSESSION, 1);
        }
        let gone = ended() || {
            // SAFETY: The handle is open, with the right to end the process.
            // It fails for a process that ends just now.
            let _ = unsafe { TerminateProcess(process, 0) };
            ended()
        };
        if gone {
            self.forget_icon();
        }
        gone
    }

    /// The app ended: its icon must not stay behind.
    fn forget_icon(self) {
        match self.icon {
            Icon::Own(icon) => remove(&icon),
            Icon::Explorers(name, image) => QUIT
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((name, image)),
        }
    }

    /// The top-level windows, shown or not.
    fn windows(&self) -> Vec<HWND> {
        unsafe extern "system" fn collect(window: HWND, data: LPARAM) -> BOOL {
            // SAFETY: EnumWindows keeps the local Vec alive for this callback.
            unsafe { &mut *(data.0 as *mut Vec<HWND>) }.push(window);
            true.into()
        }
        let mut windows: Vec<HWND> = Vec::new();
        // SAFETY: A read-only enumeration into a local Vec.
        unsafe {
            let _ = EnumWindows(Some(collect), LPARAM(&raw mut windows as isize));
        }
        windows.retain(|window| window_pid(window.0 as isize) == self.pid);
        windows
    }
}

/// `false` only if the window's app answers so, or keeps the question open
/// without being frozen: it is asking its user.
fn ask(window: HWND, message: u32, wparam: usize) -> bool {
    let mut answer = 0usize;
    // SAFETY: Messages without pointers; `answer` outlives the call. A window
    // that closed meanwhile fails at once and counts as a yes.
    unsafe {
        let answered = SendMessageTimeoutW(
            window,
            message,
            WPARAM(wparam),
            LPARAM(ENDSESSION_CLOSEAPP),
            SMTO_ABORTIFHUNG,
            ANSWER_TIMEOUT_MS,
            Some(&mut answer),
        );
        if answered.0 != 0 {
            return answer != 0;
        }
        GetLastError() != ERROR_TIMEOUT || IsHungAppWindow(window).as_bool()
    }
}

fn open(pid: u32) -> Option<OwnedHandle> {
    // SAFETY: Read-only query of the shell's window.
    let shell = window_pid(unsafe { GetShellWindow() }.0 as isize);
    if protected_pid(pid, std::process::id(), shell) {
        return None;
    }
    // SAFETY: OpenProcess hands over one valid handle, closed by the guard.
    let (raw, process) = unsafe {
        let raw = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
        .ok()?;
        (raw, OwnedHandle::from_raw_handle(raw.0))
    };
    let mut critical = BOOL::default();
    // SAFETY: A valid handle and out parameter.
    unsafe { IsProcessCritical(raw, &mut critical) }.ok()?;
    let image = crate::paths::query_process_image(raw)?;
    let explorer = image.to_lowercase().ends_with(r"\explorer.exe");
    (!critical.as_bool() && !explorer && !shared_host(&image)).then_some(process)
}

/// Takes the icon off Explorer's taskbar, where it would stay until the
/// pointer passes over it.
fn remove(icon: &TrayIcon) {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(icon.owner as *mut _),
        uID: icon.uid,
        ..Default::default()
    };
    if let IconKey::Guid(guid) = icon.key {
        data.uFlags = NIF_GUID;
        data.guidItem = GUID::from_u128(guid);
    }
    // SAFETY: A fully initialized structure; a missing icon is refused.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_known_by_its_path_not_by_its_name() {
        let path = r"{6D809377-6AF0-444B-8957-A3773F02200E}\Vendor\App.exe";
        assert!(is_program(r"C:\Program Files\vendor\app.exe", path));
        assert!(!is_program(r"C:\Users\you\bin\app.exe", path));
        assert!(is_program(r"C:\Tools\app.exe", r"C:\Tools\App.exe"));
        assert!(!is_program(r"C:\Tools\app.exe", ""));
    }

    #[test]
    fn a_tooltip_names_its_program_by_whole_words() {
        let security = "Windows Security notification icon";
        assert!(names_program(
            "Windows Security - Actions recommended.",
            security
        ));
        assert!(names_program("Claude", "Claude"));
        assert!(!names_program("Clau", "Claude"));
        assert!(!names_program("NVIDIA Settings", "NVIDIA Container"));
        assert!(!names_program("", security));
    }

    #[test]
    fn only_the_first_process_of_an_app_is_ended() {
        let process = |pid, parent| Process {
            pid,
            parent,
            program: "app.exe".into(),
        };
        assert_eq!(roots(&[process(4, 2), process(2, 1), process(5, 4)]), [2]);
    }

    #[test]
    fn this_process_and_the_shell_can_not_be_quit() {
        assert!(open(std::process::id()).is_none());
        // SAFETY: Read-only query.
        let shell = window_pid(unsafe { GetShellWindow() }.0 as isize);
        assert!(open(shell).is_none());
    }
}
