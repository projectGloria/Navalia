//! The tray icons only Explorer knows: Windows' own (Windows Security) and
//! those of apps that never tell `tray::TrayHost`. They are read from the
//! hidden-icons flyout and the taskbar through UI Automation, as a screen
//! reader would, and clicked the same way, so Navalia can list them itself
//! without showing that flyout.
//!
//! Every call here waits on Explorer: never use them on the UI thread.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::HWND,
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_READ, REG_ROUTINE_FLAGS, RRF_RT_REG_BINARY,
                RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
            },
            Variant::VARIANT,
        },
        UI::{
            Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationElement3,
                IUIAutomationInvokePattern, TreeScope_Descendants, UIA_AutomationIdPropertyId,
                UIA_ButtonControlTypeId, UIA_ControlTypePropertyId, UIA_InvokePatternId,
            },
            WindowsAndMessaging::{FindWindowExW, FindWindowW, IsWindowVisible},
        },
    },
    core::{BSTR, HSTRING, Interface, PCWSTR, PWSTR, Result, w},
};

use crate::{
    chevron::{self, ComGuard, XAML_HOST},
    icons::IconImage,
    imagery,
    tray::{IconKey, TrayIcon},
};

/// The hidden-icons flyout of Windows 11.
const FLYOUT_CLASS: PCWSTR = w!("TopLevelWindowForOverflowXamlIsland");
/// The automation id of an app's icon, in the flyout and on the taskbar.
const ICON_BUTTON: &str = "NotifyItemIcon";
/// How long Explorer may take to open its flyout the first time.
const FLYOUT_WAIT: Duration = Duration::from_millis(800);
/// Where Windows remembers every tray icon it ever showed.
const REMEMBERED: &str = r"Control Panel\NotifyIconSettings";
const PICTURE_SIDE: u32 = 32;
const PICTURE_PIXELS: u64 = 1024 * 1024;

/// One of Explorer's tray icons.
#[derive(Clone, Debug)]
pub struct OverflowIcon {
    /// Its tooltip, which also finds it again for a click.
    pub name: String,
    /// The programs known to have shown an icon with that tooltip: lowercase
    /// file names, as `TrayIcon::program`.
    pub programs: Vec<String>,
    /// The same programs with their folders, as Windows remembers them.
    pub paths: Vec<String>,
    /// Its process, or 0 if unknown.
    pub pid: u32,
    pub image: Option<IconImage>,
}

impl OverflowIcon {
    /// The icon as one for the bar, under the key it has in `order` if any.
    /// `None` without a picture, or a program to know it by later.
    #[must_use]
    pub fn for_bar(&self, order: &[String]) -> Option<TrayIcon> {
        let image = self.image.clone()?;
        let mut pixels = DefaultHasher::new();
        image.bgra.hash(&mut pixels);
        let mut icons: Vec<_> = self
            .programs
            .iter()
            .filter(|program| !program.is_empty())
            .map(|program| {
                let mut key = DefaultHasher::new();
                program.hash(&mut key);
                TrayIcon {
                    key: IconKey::Explorers(key.finish()),
                    owner: 0,
                    owner_pid: 0,
                    program: program.clone(),
                    uid: 0,
                    callback: 0,
                    version: 0,
                    tip: self.name.clone(),
                    hidden: false,
                    image: None,
                    serial: pixels.finish() | 1,
                }
            })
            .collect();
        // Windows lists the programs in no particular order.
        icons.sort_by(|a, b| a.program.cmp(&b.program));
        let index = icons
            .iter()
            .position(|icon| order.contains(&icon.preference_key()))
            .unwrap_or(0);
        let mut icon = icons.into_iter().nth(index)?;
        icon.image = Some(Arc::new(image));
        Some(icon)
    }
}

/// The icons Explorer lists now, each once.
#[must_use]
pub fn list() -> Vec<OverflowIcon> {
    let mut names: Vec<String> = Vec::new();
    let found = with_buttons(|button| {
        // SAFETY: A live element; COM is initialized by `with_buttons`.
        let name = unsafe { button.CurrentName()? }.to_string();
        if !name.trim().is_empty() && !names.contains(&name) {
            names.push(name);
        }
        Ok(false)
    });
    if let Err(error) = found {
        crate::log::line(&format!("hidden icons: {error}"));
    }
    if names.is_empty() {
        return Vec::new();
    }
    let remembered = remembered();
    names
        .into_iter()
        .map(|name| {
            let mut known: Vec<_> = remembered
                .iter()
                .filter(|entry| same_tip(&entry.tip, &name))
                .collect();
            if known.is_empty() {
                known = remembered
                    .iter()
                    .filter(|entry| same_tip_prefix(&entry.tip, &name))
                    .collect();
            }
            OverflowIcon {
                programs: known.iter().map(|entry| entry.program.clone()).collect(),
                paths: known.iter().map(|entry| entry.path.clone()).collect(),
                pid: 0,
                image: known.iter().find_map(|entry| entry.picture()),
                name,
            }
        })
        .collect()
}

/// Left-clicks the icon whose tooltip is `name`. `false` if it is gone.
#[must_use]
pub fn invoke(name: &str) -> bool {
    click(name, |button| {
        // SAFETY: A live element that supports the pattern, or an error.
        unsafe {
            button
                .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)?
                .Invoke()
        }
    })
}

/// Opens that icon's own menu, as a right click does.
#[must_use]
pub fn show_menu(name: &str) -> bool {
    click(name, |button| {
        // SAFETY: A live element; the cast fails on systems without it.
        unsafe { button.cast::<IUIAutomationElement3>()?.ShowContextMenu() }
    })
}

fn click(name: &str, action: impl Fn(&IUIAutomationElement) -> Result<()>) -> bool {
    // The app may come to the front, as it does when the taskbar is clicked.
    crate::launcher::allow_foreground();
    with_buttons(|button| {
        // SAFETY: A live element; COM is initialized by `with_buttons`.
        if same_tip(&unsafe { button.CurrentName()? }.to_string(), name) {
            action(button)?;
            return Ok(true);
        }
        Ok(false)
    })
    .and_then(|found| {
        if found {
            Ok(true)
        } else {
            with_buttons(|button| {
                // SAFETY: A live element; COM is initialized by `with_buttons`.
                if same_tip_prefix(&unsafe { button.CurrentName()? }.to_string(), name) {
                    action(button)?;
                    return Ok(true);
                }
                Ok(false)
            })
        }
    })
    .unwrap_or_else(|error| {
        crate::log::line(&format!("hidden icon click: {error}"));
        false
    })
}

/// Runs `visit` on each icon until it returns `true`.
fn with_buttons(mut visit: impl FnMut(&IUIAutomationElement) -> Result<bool>) -> Result<bool> {
    // SAFETY: COM is initialized for this thread and released by the guard
    // after every object below is dropped.
    unsafe {
        let _com = ComGuard(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok());
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let condition = automation.CreatePropertyCondition(
            UIA_AutomationIdPropertyId,
            &VARIANT::from(BSTR::from(ICON_BUTTON)),
        )?;
        let mut saw_xaml_host = false;
        for owner in [flyout(), crate::taskbar::explorer_tray()]
            .into_iter()
            .flatten()
        {
            let mut prev = None;
            while let Ok(host) = FindWindowExW(Some(owner), prev, XAML_HOST, None) {
                saw_xaml_host = true;
                prev = Some(host);
                let Ok(buttons) = automation
                    .ElementFromHandle(host)
                    .and_then(|root| root.FindAll(TreeScope_Descendants, &condition))
                else {
                    continue;
                };
                for index in 0..buttons.Length()? {
                    if visit(&buttons.GetElement(index)?)? {
                        return Ok(true);
                    }
                }
            }
        }
        if !saw_xaml_host {
            let btn_cond = automation.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_ButtonControlTypeId.0),
            )?;
            for toolbar in legacy_toolbars() {
                let Ok(buttons) = automation
                    .ElementFromHandle(toolbar)
                    .and_then(|root| root.FindAll(TreeScope_Descendants, &btn_cond))
                else {
                    continue;
                };
                for index in 0..buttons.Length()? {
                    if visit(&buttons.GetElement(index)?)? {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }
}

/// Windows 10 / Win11 21H2 fallback: `ToolbarWindow32` inside `NotifyIconOverflowWindow`
/// and `Shell_TrayWnd -> TrayNotifyWnd -> SysPager -> ToolbarWindow32`.
fn legacy_toolbars() -> Vec<HWND> {
    let mut toolbars = Vec::new();
    // SAFETY: Read-only window class lookups.
    unsafe {
        if let Ok(overflow) = FindWindowW(w!("NotifyIconOverflowWindow"), None)
            && let Ok(tb) = FindWindowExW(Some(overflow), None, w!("ToolbarWindow32"), None)
        {
            toolbars.push(tb);
        }
        if let Some(tray) = crate::taskbar::explorer_tray()
            && let Ok(notify) = FindWindowExW(Some(tray), None, w!("TrayNotifyWnd"), None)
            && let Ok(pager) = FindWindowExW(Some(notify), None, w!("SysPager"), None)
            && let Ok(tb) = FindWindowExW(Some(pager), None, w!("ToolbarWindow32"), None)
        {
            toolbars.push(tb);
        }
    }
    toolbars
}

/// Explorer's flyout. It creates the window the first time the flyout opens
/// and keeps its contents up to date from then on, so after Explorer starts
/// it is opened and closed once.
fn flyout() -> Option<HWND> {
    // SAFETY: Read-only lookups by a constant class name.
    let find = || unsafe { FindWindowW(FLYOUT_CLASS, None) }.ok();
    let visible = || {
        // SAFETY: As above.
        find().is_some_and(|window| unsafe { IsWindowVisible(window) }.as_bool())
    };
    if let Some(window) = find() {
        return Some(window);
    }
    if !chevron::press() {
        return None;
    }
    let until = Instant::now() + FLYOUT_WAIT;
    while !visible() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    // Without the focus it may already have closed; a press would reopen it.
    if visible() {
        chevron::press();
        let until = Instant::now() + FLYOUT_WAIT;
        while visible() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    find()
}

/// Whether two tooltips are the same but for their spaces and line breaks.
#[must_use]
pub fn same_tip(a: &str, b: &str) -> bool {
    a.split_whitespace().eq(b.split_whitespace()) && !a.trim().is_empty()
}

/// Leading app-name segment of a tooltip before `" - "`, `": "`, or a line break.
fn tip_prefix(tip: &str) -> &str {
    let first_line = tip.lines().next().unwrap_or("").trim();
    let end = [first_line.find(" - "), first_line.find(": ")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(first_line.len());
    first_line[..end].trim()
}

/// Fallback match for dynamic tooltips (e.g. "Windows Security - Actions recommended").
fn same_tip_prefix(a: &str, b: &str) -> bool {
    let pa = tip_prefix(a);
    let pb = tip_prefix(b);
    !pa.is_empty() && pa == pb
}

struct Remembered {
    key: String,
    tip: String,
    program: String,
    path: String,
}

impl Remembered {
    fn picture(&self) -> Option<IconImage> {
        let bytes = read_value(&self.key, w!("IconSnapshot"), RRF_RT_REG_BINARY)?;
        imagery::decode(&bytes, PICTURE_SIDE, PICTURE_PIXELS)
    }
}

fn remembered() -> Vec<Remembered> {
    let mut entries = Vec::new();
    let mut root = HKEY::default();
    // SAFETY: `root` is a valid out parameter, closed below; the name buffer
    // and its length match.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(REMEMBERED),
            None,
            KEY_READ,
            &mut root,
        )
        .is_err()
        {
            return entries;
        }
        for index in 0..16_384 {
            let mut name = [0u16; 64];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(
                root,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
            .is_err()
            {
                break;
            }
            let id = String::from_utf16_lossy(&name[..len as usize]);
            let key = format!(r"{REMEMBERED}\{id}");
            if let Some(path) = read_text(&key, w!("ExecutablePath")) {
                entries.push(Remembered {
                    tip: read_text(&key, w!("InitialTooltip")).unwrap_or_default(),
                    key,
                    // The folder may be a known-folder GUID; the name is enough.
                    program: path.rsplit('\\').next().unwrap_or_default().to_lowercase(),
                    path,
                });
            }
        }
        let _ = RegCloseKey(root);
    }
    entries
}

/// The programs whose icon had no tooltip yet when Windows first saw it.
pub(crate) fn programs_without_tip() -> Vec<String> {
    remembered()
        .into_iter()
        .filter(|entry| entry.tip.trim().is_empty())
        .map(|entry| entry.path)
        .collect()
}

fn read_text(key: &str, value: PCWSTR) -> Option<String> {
    let bytes = read_value(key, value, RRF_RT_REG_SZ)?;
    let wide: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|&unit| unit != 0)
        .collect();
    Some(String::from_utf16_lossy(&wide))
}

fn read_value(key: &str, value: PCWSTR, kind: REG_ROUTINE_FLAGS) -> Option<Vec<u8>> {
    let key = HSTRING::from(key);
    let mut size = 0u32;
    // SAFETY: The first call only asks for the size; the second writes at
    // most that many bytes into a buffer of that size.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            value,
            kind,
            None,
            None,
            Some(&mut size),
        )
        .ok()
        .ok()?;
        let mut bytes = vec![0u8; size as usize];
        RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            value,
            kind,
            None,
            Some(bytes.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
        bytes.truncate(size as usize);
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::{IconImage, OverflowIcon, same_tip};

    #[test]
    fn an_icon_for_the_bar_keeps_the_key_the_user_placed() {
        let mut icon = OverflowIcon {
            name: "Settings".into(),
            programs: vec!["b.exe".into(), "a.exe".into()],
            paths: Vec::new(),
            pid: 0,
            image: None,
        };
        assert!(icon.for_bar(&[]).is_none());
        icon.image = Some(IconImage {
            width: 1,
            height: 1,
            bgra: vec![255; 4],
        });
        let key = |order: &[String]| icon.for_bar(order).map(|icon| icon.preference_key());
        assert_eq!(key(&[]).as_deref(), Some("tray:a.exe:explorer"));
        let placed = "tray:b.exe:explorer".to_owned();
        assert_eq!(key(std::slice::from_ref(&placed)), Some(placed));
        icon.programs.clear();
        assert!(icon.for_bar(&[]).is_none());
    }

    #[test]
    fn tooltips_match_whatever_their_line_breaks() {
        assert!(same_tip("Discord\r\n2 unread", "Discord 2 unread "));
        assert!(!same_tip("Discord", "Discord 2 unread"));
        assert!(!same_tip("", " "));
    }

    #[test]
    fn dynamic_tooltips_match_by_leading_prefix() {
        assert!(super::same_tip_prefix(
            "Windows Security - No actions needed.",
            "Windows Security - Actions recommended."
        ));
        assert!(super::same_tip_prefix(
            "OneDrive: Up to date",
            "OneDrive: Syncing 3 files"
        ));
        assert!(!super::same_tip_prefix(
            "Windows Security - No actions needed.",
            "OneDrive: Up to date"
        ));
    }
}
