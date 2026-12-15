use std::{
    env,
    ffi::c_void,
    fs,
    path::{Path, PathBuf},
};

use windows::{
    Win32::{
        Storage::{
            EnhancedStorage::{PKEY_AppUserModel_ID, PKEY_Link_TargetParsingPath},
            FileSystem::GetDriveTypeW,
        },
        System::{
            Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistFile, STGM_READ},
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RegGetValueW},
        },
        UI::{
            Shell::{
                BHID_SFUIObject, CMF_NORMAL, CMINVOKECOMMANDINFO, GCS_VERBW, IContextMenu,
                IShellItem, IShellItem2, IShellLinkW, PropertiesSystem::IPropertyStore,
                SHCreateItemFromParsingName, ShellLink,
            },
            WindowsAndMessaging::{
                CreatePopupMenu, DestroyMenu, GetMenuItemCount, GetMenuItemID, SW_SHOWNORMAL,
            },
        },
    },
    core::{HSTRING, Interface, PCSTR, PCWSTR, PSTR, PWSTR, w},
};

const TASKBAND: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Taskband");

use crate::{
    tracker::{APPS_FOLDER, is_program, normalize_id},
    watch::RegistryWatch,
};

/// The apps pinned to the Windows taskbar, in the taskbar's order: desktop
/// apps by the program their shortcut opens, Store apps (Media Player, Phone
/// Link, WhatsApp...) as `shell:AppsFolder\<AppUserModelID>`.
///
/// Desktop pins are the shortcuts in `User Pinned\TaskBar`. The order, and
/// the Store apps, which have no shortcut there, come from
/// `Taskband\Favorites`, an undocumented binary list. It is only searched
/// for those shortcut names and for AppUserModelIDs, so if its format
/// changes the desktop pins still come, in alphabetical order.
///
/// Requires COM to be initialized on the calling thread.
#[must_use]
pub fn taskbar_pins() -> Vec<String> {
    taskbar_pins_if_readable().unwrap_or_default()
}

/// Like [`taskbar_pins`], but `None` when Windows' pinned list cannot be
/// read at all, so a failed read is never mistaken for "everything was
/// unpinned".
#[must_use]
pub fn taskbar_pins_if_readable() -> Option<Vec<String>> {
    let appdata = env::var("APPDATA").ok()?;
    let folder = PathBuf::from(appdata)
        .join("Microsoft\\Internet Explorer\\Quick Launch\\User Pinned\\TaskBar");
    let links = fs::read_dir(folder).map(|entries| {
        entries
            .filter_map(|entry| Some(entry.ok()?.path()))
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
            })
            .collect::<Vec<PathBuf>>()
    });
    // Either source alone still gives pins: Windows 10 may have shortcuts
    // and no `Favorites` value yet, if the taskbar was never edited.
    let (favorites, mut links) = match (favorites(), links) {
        (None, Err(_)) => return None,
        (favorites, links) => (favorites.unwrap_or_default(), links.unwrap_or_default()),
    };
    links.sort();

    // (position in Favorites, id); shortcuts it does not mention go last.
    let mut found: Vec<(usize, String)> = Vec::new();
    for link in &links {
        let Some(id) = shortcut_id(link) else {
            continue;
        };
        let position = link
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| find_utf16(&favorites, name))
            .unwrap_or(usize::MAX);
        found.push((position, id));
    }
    found.extend(
        app_user_model_ids(&favorites)
            .into_iter()
            .map(|(position, aumid)| (position, format!("shell:AppsFolder\\{aumid}"))),
    );
    // Stable: shortcuts with the same (unknown) position keep their alphabetical order.
    found.sort_by_key(|(position, _)| *position);

    let mut pins: Vec<String> = Vec::new();
    for (_, id) in found {
        if !pins.contains(&id) {
            pins.push(id);
        }
    }
    Some(pins)
}

/// Tells a window, by posting it `message`, when apps are pinned to or
/// unpinned from the Windows taskbar (from Start, Explorer or an app's own
/// menu): Explorer rewrites `Taskband` for every pin and unpin.
#[must_use]
pub fn watch(hwnd: isize, message: u32) -> Option<RegistryWatch> {
    RegistryWatch::new(TASKBAND, false, hwnd, message)
}

/// The taskbar's pinned list as Explorer stores it.
fn favorites() -> Option<Vec<u8>> {
    let key = TASKBAND;
    let mut size = 0u32;
    // SAFETY: First call only asks for the size; the second fills a buffer of that size.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            w!("Favorites"),
            RRF_RT_REG_BINARY,
            None,
            None,
            Some(&mut size),
        )
        .ok()
        .ok()?;
        let mut blob = vec![0u8; size as usize];
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            w!("Favorites"),
            RRF_RT_REG_BINARY,
            None,
            Some(blob.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .ok()?;
        blob.truncate(size as usize);
        Some(blob)
    }
}

/// Byte offset of `text`, as UTF-16, inside `blob`, ignoring ASCII case.
fn find_utf16(blob: &[u8], text: &str) -> Option<usize> {
    let needle: Vec<u8> = text
        .to_ascii_lowercase()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    if needle.is_empty() {
        return None;
    }
    let lowered: Vec<u8> = blob.iter().map(u8::to_ascii_lowercase).collect();
    lowered
        .windows(needle.len())
        .position(|window| window == needle.as_slice())
}

/// AppUserModelIDs of Store apps (`Name_publisherid!App`) found in `blob`,
/// with their byte offsets, in order. Strings may start at any byte, so
/// both alignments are read.
fn app_user_model_ids(blob: &[u8]) -> Vec<(usize, String)> {
    let mut found: Vec<(usize, String)> = Vec::new();
    for start in 0..2 {
        let units: Vec<u16> = blob[start.min(blob.len())..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        let allowed = |unit: u16| {
            char::from_u32(u32::from(unit))
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '!'))
        };
        let mut index = 0;
        while index < units.len() {
            if !allowed(units[index]) {
                index += 1;
                continue;
            }
            let begin = index;
            while index < units.len() && allowed(units[index]) {
                index += 1;
            }
            let word = String::from_utf16_lossy(&units[begin..index]);
            if is_app_user_model_id(&word) {
                found.push((start + begin * 2, word));
            }
        }
    }
    found.sort_by_key(|(position, _)| *position);
    found
}

/// `Package.Name_publisherid!AppId`, where the publisher id is 13 lowercase
/// letters and digits.
fn is_app_user_model_id(word: &str) -> bool {
    let Some((family, app)) = word.split_once('!') else {
        return false;
    };
    let Some((name, publisher)) = family.rsplit_once('_') else {
        return false;
    };
    !app.is_empty()
        && !app.contains('!')
        && !name.is_empty()
        && publisher.len() == 13
        && publisher
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// Unpins `id` from the Windows taskbar with the shell's own "Unpin from
/// taskbar" command, so unpinning in the dock unpins there too. Windows lets
/// programs unpin but not pin, so the reverse is not possible. `false` if it
/// is not pinned there or the command is missing.
///
/// Requires COM on the calling thread; it may load shell extensions, so call
/// it off the UI thread.
#[must_use]
pub fn unpin_from_taskbar(id: &str) -> bool {
    let Some(item) = pinned_item(id) else {
        return false;
    };
    invoke_verb(&item, "taskbarunpin")
}

/// What Explorer pinned for `id`: the Store app itself, or the shortcut in
/// `User Pinned\TaskBar` that opens the program.
fn pinned_item(id: &str) -> Option<String> {
    if id.starts_with("shell:AppsFolder\\") || crate::tracker::is_shortcut(id) {
        return Some(id.to_owned());
    }
    let folder = PathBuf::from(env::var("APPDATA").ok()?)
        .join("Microsoft\\Internet Explorer\\Quick Launch\\User Pinned\\TaskBar");
    fs::read_dir(folder)
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|link| link_target(link).is_some_and(|target| normalize_id(&target) == id))
        .map(|link| link.to_string_lossy().into_owned())
}

/// Runs the context menu command `verb` (canonical name) on the shell item
/// at `path`, as clicking it in Explorer would.
fn invoke_verb(path: &str, verb: &str) -> bool {
    // SAFETY: COM objects and the popup menu live for the block; the menu is
    // destroyed before returning.
    unsafe {
        let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(path), None)
        else {
            return false;
        };
        let Ok(menu) = item.BindToHandler::<_, IContextMenu>(None, &BHID_SFUIObject) else {
            return false;
        };
        let Ok(popup) = CreatePopupMenu() else {
            return false;
        };
        let mut done = false;
        if menu
            .QueryContextMenu(popup, 0, 1, 0x7FFF, CMF_NORMAL)
            .is_ok()
        {
            for position in 0..GetMenuItemCount(Some(popup)).max(0) {
                let command = GetMenuItemID(popup, position);
                if command == u32::MAX || command == 0 {
                    continue;
                }
                let offset = (command - 1) as usize;
                let mut name = [0u16; 64];
                let named = menu
                    .GetCommandString(
                        offset,
                        GCS_VERBW,
                        None,
                        PSTR(name.as_mut_ptr().cast()),
                        name.len() as u32,
                    )
                    .is_ok();
                let len = name.iter().position(|&unit| unit == 0).unwrap_or(0);
                if !named || !String::from_utf16_lossy(&name[..len]).eq_ignore_ascii_case(verb) {
                    continue;
                }
                let info = CMINVOKECOMMANDINFO {
                    cbSize: size_of::<CMINVOKECOMMANDINFO>() as u32,
                    // A command offset passed where a verb name would go.
                    lpVerb: PCSTR(offset as *const u8),
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                done = menu.InvokeCommand(&info).is_ok();
                break;
            }
        }
        let _ = DestroyMenu(popup);
        done
    }
}

/// `false` only when `id` certainly no longer exists: a program removed from
/// a fixed drive, or a Store app that was uninstalled. Programs on removable
/// or network drives count as present; they may just be unplugged.
///
/// Requires COM on the calling thread.
#[must_use]
pub fn app_exists(id: &str) -> bool {
    if id.starts_with("shell:AppsFolder\\") {
        // SAFETY: Only asks the shell whether it can resolve the item.
        return unsafe {
            SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(id), None)
        }
        .is_ok();
    }
    let path = Path::new(id);
    let Some(root) = id.get(..3).filter(|root| root.ends_with(":\\")) else {
        return true;
    };
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: Read-only query on a drive root.
    let fixed = unsafe { GetDriveTypeW(&HSTRING::from(root)) } == DRIVE_FIXED;
    !fixed || path.exists()
}

pub fn link_target(link: &Path) -> Option<String> {
    read_link(link)?.0
}

/// What the dock pins for the shortcut `link`, as the Windows taskbar does:
/// the program it opens, whatever its arguments, so the program's windows
/// gather under one icon (the arguments still apply when it is opened, see
/// [`launch_target`]); a web app's own identity, under which its windows
/// gather instead (see [`is_separate_app`]); or the shortcut itself when it
/// opens something that is not a program (a script, a document). `None` for
/// shortcuts to no file (File Explorer, Control Panel items) or to a file
/// that no longer exists.
///
/// Requires COM to be initialized on the calling thread.
#[must_use]
pub fn shortcut_id(link: &Path) -> Option<String> {
    id_from_details(link, &read_link_details(link)?)
}

fn id_from_details(link: &Path, details: &LinkDetails) -> Option<String> {
    let target = details
        .target
        .as_deref()
        .filter(|target| Path::new(target).exists())?;
    // A web app's shortcut opens a launcher (`msedge_proxy.exe`), but the
    // app's windows carry its own identity: pinned by it, they gather under
    // the pin, as on the taskbar.
    if let Some(app) = details
        .app_id
        .as_deref()
        .filter(|app| details.arguments.contains("--app-id=") || is_separate_app(app, target))
        .filter(|app| app_exists(&format!("{APPS_FOLDER}{app}")))
    {
        return Some(format!("{APPS_FOLDER}{app}"));
    }
    Some(if is_program(target) {
        normalize_id(target)
    } else {
        normalize_id(&link.to_string_lossy())
    })
}

/// The file a shortcut opens, when it opens one.
///
/// Requires COM to be initialized on the calling thread.
#[must_use]
pub fn shortcut_target(link: &Path) -> Option<String> {
    let (target, arguments) = read_link(link)?;
    let target = target?;
    if Path::new(&target)
        .file_name()?
        .eq_ignore_ascii_case("Update.exe")
    {
        let mut args = arguments.trim();
        while let Some((arg, rest)) = args.split_once(char::is_whitespace) {
            args = rest.trim_start();
            if arg.eq_ignore_ascii_case("--processStart")
                || arg.eq_ignore_ascii_case("--processStartAndWait")
            {
                let name = if let Some(quoted) = args.strip_prefix('"') {
                    quoted.split_once('"')?.0
                } else {
                    args.split_whitespace().next()?
                };
                return Some(name.to_owned());
            }
        }
    }
    Some(target)
}

/// `true` when Windows lists `app_id` as an app of its own rather than as a
/// shortcut to `program`, the program that runs it: a web app inside a
/// browser. The browser's own identity (`MSEdge`, `Chrome`) is a shortcut to
/// the browser and stays with it.
///
/// Requires COM to be initialized on the calling thread.
#[must_use]
pub fn is_separate_app(app_id: &str, program: &str) -> bool {
    // `None` = shell item does not exist (cached negative result);
    // `Some(target)` = shell item exists with optional link target path.
    static TARGETS: std::sync::Mutex<
        Option<std::collections::HashMap<String, Option<Option<String>>>>,
    > = std::sync::Mutex::new(None);
    if let Ok(guard) = TARGETS.lock()
        && let Some(map) = guard.as_ref()
        && let Some(cached) = map.get(app_id)
    {
        return match cached {
            None => false,
            Some(target) => target
                .as_deref()
                .is_none_or(|target| target != normalize_id(program)),
        };
    }
    // SAFETY: Only resolves the app's shell item and reads one property.
    let resolved = unsafe {
        SHCreateItemFromParsingName::<_, _, IShellItem2>(
            &HSTRING::from(format!("{APPS_FOLDER}{app_id}")),
            None,
        )
        .ok()
        .map(|item| {
            item.GetString(&PKEY_Link_TargetParsingPath)
                .ok()
                .and_then(|target| take_string(target))
                .map(|target| normalize_id(&target))
        })
    };
    let result = match &resolved {
        None => false,
        Some(target) => target
            .as_deref()
            .is_none_or(|target| target != normalize_id(program)),
    };
    if let Ok(mut guard) = TARGETS.lock() {
        let map = guard.get_or_insert_with(std::collections::HashMap::new);
        if map.len() >= 256 {
            map.clear();
        }
        map.insert(app_id.to_owned(), resolved);
    }
    result
}

/// The identity a shortcut gives the app it opens (`AppUserModelID`), when
/// it sets one.
fn link_app_id(link: &Path) -> Option<String> {
    // SAFETY: The shortcut is loaded into an object that lives through the read.
    let value = unsafe {
        let shell_link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        shell_link
            .cast::<IPersistFile>()
            .ok()?
            .Load(&HSTRING::from(link.as_os_str()), STGM_READ)
            .ok()?;
        shell_link
            .cast::<IPropertyStore>()
            .ok()?
            .GetValue(&PKEY_AppUserModel_ID)
            .ok()?
    };
    Some(value.to_string()).filter(|app_id| !app_id.is_empty())
}

/// `true` when `link` opens the dock item `id`: the program it targets, or,
/// for a web app pinned by its identity, the app it names.
fn opens(link: &Path, id: &str) -> bool {
    match id.strip_prefix(APPS_FOLDER) {
        Some(app_id) => link_app_id(link).is_some_and(|linked| linked == app_id),
        None => read_link(link)
            .and_then(|(target, _)| target)
            .is_some_and(|target| normalize_id(&target) == id),
    }
}

/// Reads and frees a string the shell allocated.
///
/// # Safety
/// `text` must be null or a string allocated with `CoTaskMemAlloc`.
unsafe fn take_string(text: PWSTR) -> Option<String> {
    if text.is_null() {
        return None;
    }
    // SAFETY: Guaranteed by the caller.
    unsafe {
        let value = text.to_string().ok();
        CoTaskMemFree(Some(text.0 as *const c_void));
        value.filter(|value| !value.is_empty())
    }
}

#[derive(PartialEq, Eq)]
struct FolderStamp {
    modified: Option<std::time::SystemTime>,
    entries: Vec<(std::ffi::OsString, Option<std::time::SystemTime>, u64)>,
}

struct IndexedShortcut {
    path: String,
    norm_target: Option<String>,
    has_arguments: bool,
    app_id: Option<String>,
    from_taskbar: bool,
}

struct ShortcutIndex {
    checked: std::time::Instant,
    kept_stamp: Option<FolderStamp>,
    taskbar_stamp: Option<FolderStamp>,
    items: Vec<IndexedShortcut>,
}

const SHORTCUT_INDEX_TTL: std::time::Duration = std::time::Duration::from_secs(2);

static SHORTCUT_INDEX: std::sync::Mutex<Option<ShortcutIndex>> = std::sync::Mutex::new(None);

fn invalidate_shortcut_index() {
    if let Ok(mut guard) = SHORTCUT_INDEX.lock() {
        *guard = None;
    }
}

fn folder_stamp(folder: &Option<PathBuf>) -> Option<FolderStamp> {
    let folder = folder.as_ref()?;
    let modified = fs::metadata(folder).and_then(|meta| meta.modified()).ok();
    let Ok(read) = fs::read_dir(folder) else {
        return None;
    };
    let mut entries = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !crate::tracker::is_shortcut(&name_str) {
            continue;
        }
        let (mtime, len) = entry
            .metadata()
            .map_or((None, 0), |meta| (meta.modified().ok(), meta.len()));
        entries.push((name, mtime, len));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Some(FolderStamp { modified, entries })
}

fn index_folder(folder: Option<&Path>, from_taskbar: bool, out: &mut Vec<IndexedShortcut>) {
    let Some(folder) = folder else { return };
    let Ok(read) = fs::read_dir(folder) else {
        return;
    };
    for entry in read.flatten() {
        let link = entry.path();
        let path_str = link.to_string_lossy();
        if !crate::tracker::is_shortcut(&path_str) {
            continue;
        }
        if let Some(details) = read_link_details(&link) {
            out.push(IndexedShortcut {
                path: path_str.into_owned(),
                norm_target: details.target.as_deref().map(normalize_id),
                has_arguments: !details.arguments.is_empty(),
                app_id: details.app_id,
                from_taskbar,
            });
        }
    }
}

fn with_shortcut_index<R>(f: impl FnOnce(&[IndexedShortcut]) -> R) -> R {
    let now = std::time::Instant::now();
    if let Ok(guard) = SHORTCUT_INDEX.lock()
        && let Some(cached) = guard.as_ref()
        && now.saturating_duration_since(cached.checked) < SHORTCUT_INDEX_TTL
    {
        return f(&cached.items);
    }

    let kept = kept_folder();
    let taskbar = taskbar_folder();
    let kept_stamp = folder_stamp(&kept);
    let taskbar_stamp = folder_stamp(&taskbar);

    if let Ok(mut guard) = SHORTCUT_INDEX.lock()
        && let Some(cached) = guard.as_mut()
        && cached.kept_stamp == kept_stamp
        && cached.taskbar_stamp == taskbar_stamp
    {
        cached.checked = now;
        return f(&cached.items);
    }

    let mut items = Vec::new();
    index_folder(kept.as_deref(), false, &mut items);
    index_folder(taskbar.as_deref(), true, &mut items);
    let result = f(&items);
    if let Ok(mut guard) = SHORTCUT_INDEX.lock() {
        *guard = Some(ShortcutIndex {
            checked: now,
            kept_stamp,
            taskbar_stamp,
            items,
        });
    }
    result
}

/// The shortcut to open `id` with, when one carries more than the program:
/// `wscript.exe "script.vbs"`, a browser profile, a web app. Searched among
/// the shortcuts Navalia keeps and those pinned to the Windows taskbar, only
/// when the app is opened, never on the dock's thread.
///
/// Requires COM to be initialized on the calling thread.
#[must_use]
pub fn launch_target(id: &str) -> Option<String> {
    if crate::tracker::is_shortcut(id) || id.starts_with("shell:") {
        return None;
    }
    with_shortcut_index(|items| {
        items
            .iter()
            .find(|item| item.has_arguments && item.norm_target.as_deref() == Some(id))
            .map(|item| item.path.clone())
    })
}

/// Any shortcut, kept by Navalia or pinned to the Windows taskbar, that opens
/// the program `id`, with or without arguments. It carries the identity
/// Windows gives the program's jump list (`AppUserModelID`).
///
/// Requires COM to be initialized on the calling thread.
#[must_use]
pub fn shortcut_for_program(id: &str) -> Option<String> {
    if crate::tracker::is_shortcut(id) || id.starts_with("shell:") {
        return None;
    }
    with_shortcut_index(|items| {
        items
            .iter()
            .find(|item| item.norm_target.as_deref() == Some(id))
            .map(|item| item.path.clone())
    })
}

/// The shortcut Navalia keeps for the program `id` (see [`keep_shortcut`]),
/// which gives its pin its name and icon. Only Navalia's own folder, which
/// is usually empty: cheap enough for every icon lookup. A web app pinned by
/// its identity also takes its shortcut on the taskbar, which holds the name
/// and icon the user gave it.
///
/// Requires COM to be initialized on the calling thread.
#[must_use]
pub fn kept_shortcut_for(id: &str) -> Option<String> {
    if crate::tracker::is_shortcut(id) {
        return None;
    }
    if let Some(app_id) = id.strip_prefix(APPS_FOLDER) {
        return with_shortcut_index(|items| {
            items
                .iter()
                .find(|item| item.app_id.as_deref() == Some(app_id))
                .map(|item| item.path.clone())
        });
    }
    if id.starts_with("shell:") {
        return None;
    }
    with_shortcut_index(|items| {
        items
            .iter()
            .find(|item| !item.from_taskbar && item.norm_target.as_deref() == Some(id))
            .map(|item| item.path.clone())
    })
}

/// The folder where Navalia keeps its own copy of shortcuts pinned from
/// elsewhere (the desktop, Downloads), as the taskbar keeps `User Pinned`:
/// the pin keeps working if the original is moved or deleted.
fn kept_folder() -> Option<PathBuf> {
    Some(PathBuf::from(env::var_os("APPDATA")?).join("Navalia\\Pins"))
}

fn taskbar_folder() -> Option<PathBuf> {
    Some(
        PathBuf::from(env::var_os("APPDATA")?)
            .join("Microsoft\\Internet Explorer\\Quick Launch\\User Pinned\\TaskBar"),
    )
}

/// Pins the shortcut `link`, dropped on the dock, and returns the pin id
/// ([`shortcut_id`]). When the shortcut is needed to open it (it is the pin
/// itself, or it carries arguments), Navalia keeps a copy: the pin keeps
/// working if the original is moved or deleted. One kept shortcut per
/// program, as on the taskbar: the newest replaces the older one.
#[must_use]
pub fn keep_shortcut(link: &Path) -> Option<String> {
    let details = read_link_details(link)?;
    let id = id_from_details(link, &details)?;
    let is_link = crate::tracker::is_shortcut(&id);
    if !is_link && details.arguments.is_empty() {
        return Some(id);
    }
    let folder = kept_folder()?;
    let parent = link.parent()?;
    if [Some(&folder), taskbar_folder().as_ref()]
        .into_iter()
        .flatten()
        .any(|managed| same_path(parent, managed))
    {
        return Some(id);
    }
    let contents = fs::read(link).ok()?;
    fs::create_dir_all(&folder).ok()?;
    if !is_link {
        forget_shortcut(&id);
    }
    let stem = link.file_stem()?.to_string_lossy().into_owned();
    for attempt in 1..100 {
        let name = if attempt == 1 {
            format!("{stem}.lnk")
        } else {
            format!("{stem} ({attempt}).lnk")
        };
        let kept = folder.join(name);
        match fs::read(&kept) {
            Ok(existing) if existing == contents => {}
            Ok(_) => continue,
            Err(_) => {
                fs::write(&kept, &contents).ok()?;
                invalidate_shortcut_index();
            }
        }
        return Some(if is_link {
            normalize_id(&kept.to_string_lossy())
        } else {
            id
        });
    }
    None
}

/// Deletes what Navalia kept to open `id` once it is no longer pinned: the
/// kept shortcut itself, or the kept shortcuts that open that program. The
/// taskbar's and the user's own shortcuts are never touched.
///
/// Requires COM to be initialized on the calling thread.
pub fn forget_shortcut(id: &str) {
    let Some(folder) = kept_folder() else {
        return;
    };
    if crate::tracker::is_shortcut(id) {
        let path = Path::new(id);
        if path
            .parent()
            .is_some_and(|parent| same_path(parent, &folder))
            && fs::remove_file(path).is_ok()
        {
            invalidate_shortcut_index();
        }
        return;
    }
    let mut removed = false;
    for link in fs::read_dir(&folder)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
    {
        if opens(&link, id) && fs::remove_file(link).is_ok() {
            removed = true;
        }
    }
    if removed {
        invalidate_shortcut_index();
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
}

struct LinkDetails {
    target: Option<String>,
    arguments: String,
    app_id: Option<String>,
    /// The icon the shortcut names (`file`, `index`), environment variables
    /// expanded; `None` when it shows its target's first icon.
    icon: Option<(String, i32)>,
}

/// Reads a shortcut's target path, arguments, and optional `AppUserModelID`
/// using a single `IShellLinkW` load and stack UTF-16 buffers.
fn read_link_details(link: &Path) -> Option<LinkDetails> {
    // SAFETY: COM calls use stack buffers and strings that live through each call.
    unsafe {
        let shell_link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        shell_link
            .cast::<IPersistFile>()
            .ok()?
            .Load(&HSTRING::from(link.as_os_str()), STGM_READ)
            .ok()?;
        let text = |buffer: &[u16]| {
            let len = buffer
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(buffer.len());
            String::from_utf16_lossy(&buffer[..len])
        };
        let mut path = [0u16; 1024];
        let target = shell_link
            .GetPath(&mut path, std::ptr::null_mut(), 0)
            .ok()
            .map(|()| text(&path))
            .filter(|target| !target.is_empty());
        let mut arguments = [0u16; 1024];
        let arguments = shell_link
            .GetArguments(&mut arguments)
            .map_or_else(|_| String::new(), |()| text(&arguments));
        let app_id = shell_link
            .cast::<IPropertyStore>()
            .ok()
            .and_then(|store| store.GetValue(&PKEY_AppUserModel_ID).ok())
            .map(|value| value.to_string())
            .filter(|app_id| !app_id.is_empty());
        let mut icon_file = [0u16; 1024];
        let mut icon_index = 0i32;
        let icon = shell_link
            .GetIconLocation(&mut icon_file, &mut icon_index)
            .ok()
            .map(|()| expand_environment(&text(&icon_file)))
            .filter(|file| !file.trim().is_empty())
            .map(|file| (file, icon_index));
        Some(LinkDetails {
            target,
            arguments: arguments.trim().to_owned(),
            app_id,
            icon,
        })
    }
}

/// `text` with each `%NAME%` replaced by that environment variable, as
/// shortcuts write icon locations (`%ProgramFiles%\App\app.exe`). A name
/// that is not set is left as it is.
fn expand_environment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            out.push_str(&rest[start..]);
            return out;
        };
        match env::var(&after[..end]) {
            Ok(value) if end > 0 => out.push_str(&value),
            _ => out.push_str(&rest[start..start + end + 2]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// A program's icon as the Start menu and the taskbar show it, when that is
/// not the first icon in its file: `(file, index)`.
///
/// Some programs carry the icons of several editions and say in their
/// shortcut which one is theirs: Brave Beta's `brave.exe` starts with the
/// orange icon of the stable channel, and its shortcut names the blue one,
/// `brave.exe,9` (Chrome, Edge and their channels do the same). Windows
/// shows a running program with its shortcut's icon, so the dock does too.
///
/// Taken from a shortcut that opens `id`, pinned to the taskbar first, then
/// in the Start menu; one without arguments first. One with arguments
/// counts only when it names an icon in the program itself (Chromium's
/// shortcuts add `--source-shortcut-location`): a profile's or a web app's
/// shortcut names an icon file of its own. `None` when none names another
/// icon. The shortcuts are read at most once a minute, and only when an
/// icon is not cached yet.
///
/// Requires COM to be initialized on the calling thread.
#[must_use]
pub fn program_icon_location(id: &str) -> Option<(String, i32)> {
    type Icons = Vec<(String, (String, i32))>;
    const TTL: std::time::Duration = std::time::Duration::from_secs(60);
    static INDEX: std::sync::Mutex<Option<(std::time::Instant, std::sync::Arc<Icons>)>> =
        std::sync::Mutex::new(None);

    if !is_program(id) {
        return None;
    }
    let cached = INDEX
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .filter(|(built, _)| built.elapsed() < TTL)
        .map(|(_, icons)| icons);
    let icons = cached.unwrap_or_else(|| {
        let start_menu = |root: &str| {
            env::var_os(root)
                .map(|root| PathBuf::from(root).join(r"Microsoft\Windows\Start Menu\Programs"))
        };
        let mut links = Vec::new();
        for folder in [
            taskbar_folder(),
            start_menu("APPDATA"),
            start_menu("ProgramData"),
        ]
        .into_iter()
        .flatten()
        {
            collect_shortcuts(&folder, 3, &mut links);
        }
        let mut icons: Vec<(bool, String, (String, i32))> = links
            .iter()
            .filter_map(|link| {
                let details = read_link_details(link)?;
                let target = normalize_id(details.target.as_deref()?);
                let icon = details.icon?;
                let has_arguments = !details.arguments.is_empty();
                // A shortcut with arguments may open a profile or a web app,
                // whose icon is a file of its own; one of the program's own
                // icons is still its edition's.
                (!has_arguments || normalize_id(&icon.0) == target).then_some((
                    has_arguments,
                    target,
                    icon,
                ))
            })
            .collect();
        // Stable: shortcuts without arguments first, each in folder order.
        icons.sort_by_key(|(has_arguments, _, _)| *has_arguments);
        let icons: Icons = icons
            .into_iter()
            .map(|(_, target, icon)| (target, icon))
            .collect();
        let icons = std::sync::Arc::new(icons);
        if let Ok(mut guard) = INDEX.lock() {
            *guard = Some((std::time::Instant::now(), std::sync::Arc::clone(&icons)));
        }
        icons
    });
    chosen_icon(id, &icons)
}

/// The first icon location given for `id`, unless it is `id`'s first icon.
fn chosen_icon(id: &str, icons: &[(String, (String, i32))]) -> Option<(String, i32)> {
    icons
        .iter()
        .find(|(target, _)| target == id)
        .map(|(_, location)| location.clone())
        .filter(|(file, index)| !(*index == 0 && normalize_id(file) == id))
}

/// The shortcuts in `folder` and, up to `depth` levels down, its subfolders;
/// those at the top of a folder first.
fn collect_shortcuts(folder: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(read) = fs::read_dir(folder) else {
        return;
    };
    let mut entries: Vec<_> = read
        .flatten()
        .filter_map(|entry| Some((entry.file_type().ok()?.is_dir(), entry.path())))
        .collect();
    entries.sort();
    for (is_folder, path) in entries {
        if is_folder {
            if depth > 0 {
                collect_shortcuts(&path, depth - 1, out);
            }
        } else if crate::tracker::is_shortcut(&path.to_string_lossy()) {
            out.push(path);
        }
    }
}

/// The program a shortcut opens (`None` when it points at no file, such as
/// a Control Panel item) and its arguments.
fn read_link(link: &Path) -> Option<(Option<String>, String)> {
    let details = read_link_details(link)?;
    Some((details.target, details.arguments))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn favorites_should_give_store_apps_and_shortcuts_in_taskbar_order() {
        // Shaped like the real blob: binary noise around UTF-16 names, one of
        // them at an odd offset.
        let mut blob = vec![0x14, 0x00, 0x1f, 0x80];
        blob.extend(utf16("File Explorer.lnk"));
        blob.extend([0x00, 0x00, 0x07]);
        blob.extend(utf16(
            "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic",
        ));
        blob.extend([0x00, 0x00, 0x49]);
        blob.extend(utf16("Brave.lnk"));

        let explorer = find_utf16(&blob, "file explorer.lnk");
        let brave = find_utf16(&blob, "Brave.lnk");
        let store = app_user_model_ids(&blob);
        assert_eq!(store.len(), 1);
        assert_eq!(
            store[0].1,
            "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"
        );
        assert!(explorer < Some(store[0].0) && Some(store[0].0) < brave);
    }

    #[test]
    fn a_program_takes_the_icon_its_shortcut_names() {
        let beta = r"c:\program files\bravesoftware\brave-browser-beta\application\brave.exe";
        let stable = r"c:\program files\bravesoftware\brave-browser\application\brave.exe";
        let icons = vec![
            (stable.to_owned(), (stable.to_uppercase(), 0)),
            (beta.to_owned(), (beta.to_uppercase(), 9)),
        ];
        assert_eq!(chosen_icon(beta, &icons), Some((beta.to_uppercase(), 9)));
        // Its own first icon is the one the program shows anyway.
        assert_eq!(chosen_icon(stable, &icons), None);
        assert_eq!(chosen_icon(r"c:\other.exe", &icons), None);
    }

    #[test]
    fn environment_variables_in_icon_locations_are_expanded() {
        let root = env::var("SystemRoot").unwrap_or_default();
        assert_eq!(
            expand_environment(r"%SystemRoot%\notepad.exe"),
            format!(r"{root}\notepad.exe")
        );
        assert_eq!(expand_environment("100%"), "100%");
        assert_eq!(expand_environment("%%"), "%%");
        assert_eq!(
            expand_environment(r"%NAVALIA_SURELY_UNSET%\a"),
            r"%NAVALIA_SURELY_UNSET%\a"
        );
    }

    #[test]
    fn app_user_model_id_should_need_a_publisher_id_and_an_app() {
        assert!(is_app_user_model_id(
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
        ));
        assert!(!is_app_user_model_id("Microsoft.Windows.Explorer"));
        assert!(!is_app_user_model_id(
            "Microsoft.ZuneMusic_11.2312.8.0_x64__8wekyb3d8bbwe"
        ));
        assert!(!is_app_user_model_id("Name_8wekyb3d8bbwe!"));
    }
}
