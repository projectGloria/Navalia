//! The tray icons only Explorer knows: Windows' own (Windows Security) and
//! those of apps that never tell `tray::TrayHost`. They are read from the
//! hidden-icons flyout and the taskbar through UI Automation, as a screen
//! reader would, and clicked the same way, so Navalia can list them itself
//! without showing that flyout.
//!
//! Every call here waits on Explorer: never use them on the UI thread.

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::HWND,
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, CLSIDFromString, COINIT_MULTITHREADED, CoCreateInstance,
                CoInitializeEx, CoTaskMemFree,
            },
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
            Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath},
            WindowsAndMessaging::{FindWindowExW, FindWindowW, IsWindowVisible},
        },
    },
    core::{BSTR, HSTRING, Interface, PCWSTR, PWSTR, Result, w},
};

use crate::{
    chevron::{self, ComGuard, XAML_HOST},
    icons::{self, IconImage},
    imagery, names,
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
    let mut folder_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut desc_cache: HashMap<String, Option<String>> = HashMap::new();
    names
        .into_iter()
        .map(|name| {
            let mut known: Vec<&Remembered> = remembered
                .iter()
                .filter(|entry| same_tip(&entry.tip, &name))
                .collect();
            if known.is_empty() {
                known = remembered
                    .iter()
                    .filter(|entry| same_tip_prefix(&entry.tip, &name))
                    .collect();
            }
            if known.is_empty() {
                known = match_without_tip(&remembered, &name, &mut folder_cache, &mut desc_cache);
            }
            OverflowIcon {
                programs: known.iter().map(|entry| entry.program_key()).collect(),
                paths: known.iter().map(|entry| entry.path.clone()).collect(),
                pid: 0,
                image: known
                    .iter()
                    .find_map(|entry| entry.picture(&mut folder_cache)),
                name,
            }
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClickResult {
    Invoked,
    Missing,
    Ambiguous,
    Failed,
}

fn unique_button(names: &[String], name: &str) -> std::result::Result<usize, ClickResult> {
    // Exact matches outrank prefixes. Never let enumeration order choose an account.
    for compare in [same_tip, same_tip_prefix] {
        let mut matches = names
            .iter()
            .enumerate()
            .filter(|(_, candidate)| compare(candidate, name));
        if let Some((index, _)) = matches.next() {
            return if matches.next().is_none() {
                Ok(index)
            } else {
                Err(ClickResult::Ambiguous)
            };
        }
    }
    Err(ClickResult::Missing)
}

/// Resolve and invoke on the same worker, retaining COM until all elements drop.
/// UI Automation exposes a default action and a context menu, no mouse gestures.
pub fn activate(name: &str, right: bool) -> ClickResult {
    crate::launcher::allow_foreground();
    // SAFETY: Balance successful initialization after the last element drops.
    let _com = ComGuard(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok());
    for attempt in 0..2 {
        let mut names = Vec::new();
        let mut buttons = Vec::new();
        let lookup = with_buttons(|button| {
            // SAFETY: The element belongs to this apartment.
            names.push(unsafe { button.CurrentName()? }.to_string());
            buttons.push(button.clone());
            Ok(false)
        });
        if let Err(error) = lookup {
            crate::log::line(&format!("hidden icon lookup: {error}"));
            return ClickResult::Failed;
        }
        let button = match unique_button(&names, name) {
            Ok(index) => &buttons[index],
            Err(ClickResult::Missing) if attempt == 0 => continue,
            Err(reason) => return reason,
        };
        // SAFETY: COM and the selected element are live for the entire call.
        let result = unsafe {
            if right {
                button
                    .cast::<IUIAutomationElement3>()
                    .and_then(|item| item.ShowContextMenu())
            } else {
                button
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    .and_then(|pattern| pattern.Invoke())
            }
        };
        return match result {
            Ok(()) => ClickResult::Invoked,
            Err(error) => {
                crate::log::line(&format!("hidden icon invocation: {error}"));
                ClickResult::Failed
            }
        };
    }
    ClickResult::Missing
}

#[must_use]
pub fn invoke(name: &str) -> bool {
    activate(name, false) == ClickResult::Invoked
}

#[must_use]
pub fn show_menu(name: &str) -> bool {
    activate(name, true) == ClickResult::Invoked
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

/// Leading app-name segment of a tooltip before `" - "`, `" — "`, `" – "`,
/// `": "`, a version suffix (`" v1..."`), or a line break.
fn tip_prefix(tip: &str) -> &str {
    let first_line = tip.lines().next().unwrap_or("").trim();
    let version = first_line.find(" v").filter(|&i| {
        first_line[i + 2..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_digit())
    });
    let end = [
        first_line.find(" - "),
        first_line.find(" \u{2014} "),
        first_line.find(" \u{2013} "),
        first_line.find(": "),
        version,
    ]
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
    !pa.is_empty() && pa.eq_ignore_ascii_case(pb)
}

/// Well-known Windows shell tray icon GUIDs that register with an empty
/// `InitialTooltip` in `NotifyIconSettings`.
const WINDOWS_SECURITY_GUID: &str = "{BA82E2DC-F405-47AD-B032-CF0FAA0E3933}";
const WINDOWS_UPDATE_GUID: &str = "{7820AE78-23E3-4229-82C1-E41CB67D5B9C}";

fn snapshot_cache() -> &'static Mutex<HashMap<String, (u64, IconImage)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (u64, IconImage)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn resolve_known_folder_path(
    raw: &str,
    cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    if !raw.starts_with('{') {
        return Some(raw.to_owned());
    }
    let close = raw.find('}')?;
    let guid_str = &raw[..=close];
    let rest = raw[close + 1..].trim_start_matches('\\');
    let base = cache
        .entry(guid_str.to_ascii_uppercase())
        .or_insert_with(|| {
            // SAFETY: CLSIDFromString parses a `{GUID}` string; SHGetKnownFolderPath
            // returns a CoTaskMem-allocated UTF-16 path freed below.
            unsafe {
                let guid = CLSIDFromString(&HSTRING::from(guid_str)).ok()?;
                let ptr = SHGetKnownFolderPath(&guid, KF_FLAG_DEFAULT, None).ok()?;
                let text = ptr.to_string().ok();
                CoTaskMemFree(Some(ptr.as_ptr().cast()));
                text
            }
        })
        .clone()?;
    if rest.is_empty() {
        Some(base)
    } else {
        Some(format!("{}\\{rest}", base.trim_end_matches('\\')))
    }
}

fn match_without_tip<'a>(
    remembered: &'a [Remembered],
    name: &str,
    folder_cache: &mut HashMap<String, Option<String>>,
    desc_cache: &mut HashMap<String, Option<String>>,
) -> Vec<&'a Remembered> {
    let lower_name = name.to_lowercase();
    let prefix = tip_prefix(name).to_lowercase();

    // 1. Match well-known Explorer/Windows system icons by IconGuid when tooltip
    // clearly refers to them (e.g. Windows Update, Windows Security).
    if lower_name.contains("windows update") || lower_name.contains("restart required") {
        let hits: Vec<_> = remembered
            .iter()
            .filter(|entry| entry.guid.eq_ignore_ascii_case(WINDOWS_UPDATE_GUID))
            .collect();
        if !hits.is_empty() {
            return hits;
        }
    }
    if lower_name.contains("windows security") {
        let hits: Vec<_> = remembered
            .iter()
            .filter(|entry| {
                entry.guid.eq_ignore_ascii_case(WINDOWS_SECURITY_GUID)
                    || entry.program == "securityhealthsystray.exe"
            })
            .collect();
        if !hits.is_empty() {
            return hits;
        }
    }

    if prefix.is_empty() {
        return Vec::new();
    }

    // 2. Match executable file stem (fast, no disk I/O): covers apps that
    // register with an empty `InitialTooltip` (Discord, Ollama, Claude, etc.).
    let stem_hits: Vec<_> = remembered
        .iter()
        .filter(|entry| {
            let stem = entry.program.strip_suffix(".exe").unwrap_or(&entry.program);
            stem.len() >= 3
                && entry.program != "explorer.exe"
                && (prefix == stem || prefix.starts_with(stem) || stem.starts_with(&prefix))
        })
        .collect();
    if !stem_hits.is_empty() {
        return stem_hits;
    }

    // 3. Match executable FileDescription (e.g. localized Windows Security,
    // third-party apps whose exe name differs from their tooltip).
    let mut desc_hits = Vec::new();
    for entry in remembered {
        if entry.program == "explorer.exe" {
            continue;
        }
        let Some(resolved) = resolve_known_folder_path(&entry.path, folder_cache) else {
            continue;
        };
        let desc = desc_cache
            .entry(resolved.clone())
            .or_insert_with(|| names::file_description(&resolved).map(|d| d.to_lowercase()));
        let Some(desc) = desc.as_deref() else {
            continue;
        };
        if !desc.is_empty() && (desc.starts_with(&prefix) || prefix.starts_with(desc)) {
            desc_hits.push(entry);
        }
    }
    desc_hits
}

struct Remembered {
    id: String,
    key: String,
    tip: String,
    guid: String,
    program: String,
    path: String,
}

impl Remembered {
    /// Explorer-hosted system tray icons (like Windows Update) share
    /// `explorer.exe`. Give them a distinct key so `KnownApps` (which excludes
    /// `explorer.exe`) never hides them and `for_bar` can identify them.
    fn program_key(&self) -> String {
        if self.program == "explorer.exe" {
            if !self.guid.is_empty() {
                format!("explorer:{}", self.guid.to_lowercase())
            } else {
                format!("explorer:{}", self.id)
            }
        } else {
            self.program.clone()
        }
    }

    fn picture(&self, folder_cache: &mut HashMap<String, Option<String>>) -> Option<IconImage> {
        if let Some(bytes) = read_value(&self.key, w!("IconSnapshot"), RRF_RT_REG_BINARY) {
            let mut hasher = DefaultHasher::new();
            bytes.hash(&mut hasher);
            let digest = hasher.finish();
            if let Ok(cache) = snapshot_cache().lock()
                && let Some((cached_digest, image)) = cache.get(&self.id)
                && *cached_digest == digest
            {
                return Some(image.clone());
            }
            if let Some(image) = imagery::decode(&bytes, PICTURE_SIDE, PICTURE_PIXELS) {
                if let Ok(mut cache) = snapshot_cache().lock() {
                    if cache.len() >= 128 {
                        cache.clear();
                    }
                    cache.insert(self.id.clone(), (digest, image.clone()));
                }
                return Some(image);
            }
        }
        // Fallback: extract the icon directly from the resolved executable path.
        let resolved = resolve_known_folder_path(&self.path, folder_cache)?;
        icons::load_icon(&resolved, PICTURE_SIDE).ok()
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
            let subkey = HSTRING::from(&id);
            if let Some(path) = read_text_from(root, &subkey, w!("ExecutablePath")) {
                let tip = read_text_from(root, &subkey, w!("InitialTooltip")).unwrap_or_default();
                let guid = read_text_from(root, &subkey, w!("IconGuid")).unwrap_or_default();
                let key = format!(r"{REMEMBERED}\{id}");
                entries.push(Remembered {
                    id,
                    tip,
                    guid,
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

fn read_text_from(root: HKEY, subkey: &HSTRING, value: PCWSTR) -> Option<String> {
    let bytes = read_value_from(root, subkey, value, RRF_RT_REG_SZ)?;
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
    read_value_from(HKEY_CURRENT_USER, &HSTRING::from(key), value, kind)
}

fn read_value_from(
    root: HKEY,
    subkey: &HSTRING,
    value: PCWSTR,
    kind: REG_ROUTINE_FLAGS,
) -> Option<Vec<u8>> {
    let mut size = 0u32;
    // SAFETY: The first call only asks for the size; the second writes at
    // most that many bytes into a buffer of that size.
    unsafe {
        RegGetValueW(root, subkey, value, kind, None, None, Some(&mut size))
            .ok()
            .ok()?;
        let mut bytes = vec![0u8; size as usize];
        RegGetValueW(
            root,
            subkey,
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
    fn ambiguous_buttons_never_use_enumeration_order() {
        use super::{ClickResult, unique_button};
        let names = ["Mail - A".to_owned(), "Mail - B".to_owned()];
        assert_eq!(
            unique_button(&names, "Mail - C"),
            Err(ClickResult::Ambiguous)
        );
        assert_eq!(unique_button(&names, "Mail - B"), Ok(1));
        assert_eq!(
            unique_button(&["Mail".into(), "Mail".into()], "Mail"),
            Err(ClickResult::Ambiguous)
        );
        assert_eq!(unique_button(&names, "Other"), Err(ClickResult::Missing));
        assert_eq!(unique_button(&names[..1], "Mail - New"), Ok(0));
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
