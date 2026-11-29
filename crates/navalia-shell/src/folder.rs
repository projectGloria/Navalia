//! A folder's contents as Explorer lists them, for the dock's folder menu,
//! and the standard dialog to choose that folder.

use std::{fs, io, os::windows::fs::MetadataExt};

use windows::{
    Win32::{
        Foundation::{E_FAIL, HWND},
        Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
        UI::{
            Shell::{
                Common::COMDLG_FILTERSPEC, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
                FOS_NODEREFERENCELINKS, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
                IShellItem, SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_DISPLAYNAME,
                SHGFI_ICON, SHGFI_SMALLICON, SHGetFileInfoW, SIGDN_FILESYSPATH, StrCmpLogicalW,
            },
            WindowsAndMessaging::DestroyIcon,
        },
    },
    core::{HSTRING, PCWSTR, w},
};

use crate::icons::{IconImage, icon_image};

const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// An item of a folder, as Explorer shows it.
#[derive(Clone, Debug)]
pub struct FolderItem {
    pub path: String,
    /// The name Explorer shows: without `.lnk`, and without the extension
    /// when Explorer hides extensions.
    pub name: String,
    pub is_folder: bool,
    /// Explorer's small icon, `None` if the shell has none.
    pub icon: Option<IconImage>,
}

struct Candidate {
    path: String,
    fallback_name: String,
    sort_key: HSTRING,
    is_folder: bool,
}

/// The items of `folder`: folders first, then files, each in Explorer's
/// order ("2" before "10"). Hidden and system items are left out, as in
/// Explorer by default (`desktop.ini`).
///
/// Requires COM to be initialized on the calling thread.
pub fn list(folder: &str) -> io::Result<Vec<FolderItem>> {
    list_limited(folder, usize::MAX)
}

/// Like [`list`], but keeps at most `limit` sorted entries before querying
/// shell display names and icons.
///
/// Requires COM to be initialized on the calling thread.
pub fn list_limited(folder: &str, limit: usize) -> io::Result<Vec<FolderItem>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut candidates: Vec<Candidate> = fs::read_dir(folder)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            let attrs = meta.file_attributes();
            if attrs & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0 {
                return None;
            }
            let path = entry.path();
            // Follow junctions/symlinks via `fs::metadata` only when needed.
            let is_folder = if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                fs::metadata(&path).is_ok_and(|target| target.is_dir())
            } else {
                meta.is_dir()
            };
            let fallback_name = entry.file_name().to_string_lossy().into_owned();
            let sort_key = HSTRING::from(&fallback_name);
            Some(Candidate {
                path: path.to_string_lossy().into_owned(),
                fallback_name,
                sort_key,
                is_folder,
            })
        })
        .collect();
    candidates.sort_by(|a, b| {
        b.is_folder.cmp(&a.is_folder).then_with(|| {
            // SAFETY: Both `HSTRING` buffers live across the comparison.
            unsafe { StrCmpLogicalW(&a.sort_key, &b.sort_key) }.cmp(&0)
        })
    });
    candidates.truncate(limit);
    let mut items: Vec<FolderItem> = candidates
        .into_iter()
        .map(|candidate| {
            let (name, icon) = shell_info(&candidate.path);
            let name = name.unwrap_or(candidate.fallback_name);
            FolderItem {
                path: candidate.path,
                name,
                is_folder: candidate.is_folder,
                icon,
            }
        })
        .collect();
    if items.len() > 1 {
        let keys: Vec<HSTRING> = items.iter().map(|item| HSTRING::from(&item.name)).collect();
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by(|&a, &b| {
            items[b].is_folder.cmp(&items[a].is_folder).then_with(|| {
                // SAFETY: Both pre-encoded strings live for the comparison.
                unsafe { StrCmpLogicalW(&keys[a], &keys[b]) }.cmp(&0)
            })
        });
        let mut sorted = Vec::with_capacity(items.len());
        let mut slots: Vec<Option<FolderItem>> = items.into_iter().map(Some).collect();
        for index in order {
            if let Some(item) = slots[index].take() {
                sorted.push(item);
            }
        }
        items = sorted;
    }
    Ok(items)
}

/// The display name and small icon the shell gives `path`.
fn shell_info(path: &str) -> (Option<String>, Option<IconImage>) {
    let mut info = SHFILEINFOW::default();
    // SAFETY: `info` is a buffer of the declared size; the icon written to it
    // is ours and destroyed below.
    let found = unsafe {
        SHGetFileInfoW(
            &HSTRING::from(path),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&raw mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_SMALLICON | SHGFI_DISPLAYNAME,
        )
    };
    if found == 0 {
        return (None, None);
    }
    let icon = (!info.hIcon.is_invalid()).then(|| {
        let image = icon_image(info.hIcon);
        // SAFETY: SHGetFileInfo gave us this icon; it is not used afterward.
        unsafe {
            let _ = DestroyIcon(info.hIcon);
        }
        image
    });
    let length = info
        .szDisplayName
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(info.szDisplayName.len());
    let name = String::from_utf16_lossy(&info.szDisplayName[..length]);
    ((!name.is_empty()).then_some(name), icon.flatten())
}

/// Asks for a folder with the standard Windows dialog, opened at `initial`;
/// `None` if the user cancels. `owner` is the window the dialog belongs to.
///
/// Initializes COM on the calling thread for the duration of the call.
#[must_use]
pub fn pick(owner: isize, initial: Option<&str>) -> Option<String> {
    pick_with(owner, initial, Pick::Folder)
}

/// Asks for an app, a shortcut or any other file with the standard Windows
/// dialog, opened next to `initial`; `None` if the user cancels. A shortcut
/// is returned as itself, not its target, so its arguments are kept (as for
/// pins, issue #8). `apps` and `all` name the dialog's two file types: apps
/// and shortcuts, and every file.
///
/// Initializes COM on the calling thread for the duration of the call.
#[must_use]
pub fn pick_file(owner: isize, initial: Option<&str>, apps: &str, all: &str) -> Option<String> {
    pick_with(owner, initial, Pick::File { apps, all })
}

/// What the standard dialog asks for.
#[derive(Clone, Copy)]
enum Pick<'a> {
    Folder,
    /// Names of the two file types listed.
    File {
        apps: &'a str,
        all: &'a str,
    },
}

fn pick_with(owner: isize, initial: Option<&str>, kind: Pick<'_>) -> Option<String> {
    // SAFETY: Balanced below, once every COM object is released.
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let picked = pick_in_apartment(owner, initial, kind);
    if com.is_ok() {
        // SAFETY: Balances the successful initialization above.
        unsafe { CoUninitialize() };
    }
    picked.ok()
}

/// The folder a dialog opens in: `initial` itself for a folder, the folder
/// holding it for a file. `None` for anything that is not a path (a URI).
fn start_folder(initial: &str, kind: Pick<'_>) -> Option<String> {
    match kind {
        Pick::Folder => Some(initial.to_owned()),
        Pick::File { .. } => std::path::Path::new(initial)
            .parent()
            .filter(|parent| parent.is_absolute())
            .map(|parent| parent.to_string_lossy().into_owned()),
    }
}

fn pick_in_apartment(
    owner: isize,
    initial: Option<&str>,
    kind: Pick<'_>,
) -> windows::core::Result<String> {
    // SAFETY: COM calls with arguments that live for each call; the path the
    // dialog returns is freed once copied.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let options = dialog.GetOptions()? | FOS_FORCEFILESYSTEM;
        match kind {
            Pick::Folder => dialog.SetOptions(options | FOS_PICKFOLDERS)?,
            Pick::File { apps, all } => {
                dialog.SetOptions(options | FOS_FILEMUSTEXIST | FOS_NODEREFERENCELINKS)?;
                let (apps, all) = (HSTRING::from(apps), HSTRING::from(all));
                let types = [
                    COMDLG_FILTERSPEC {
                        pszName: PCWSTR(apps.as_ptr()),
                        pszSpec: w!("*.exe;*.lnk;*.url;*.appref-ms"),
                    },
                    COMDLG_FILTERSPEC {
                        pszName: PCWSTR(all.as_ptr()),
                        pszSpec: w!("*.*"),
                    },
                ];
                dialog.SetFileTypes(&types)?;
            }
        }
        if let Some(start) = initial
            .and_then(|path| start_folder(path, kind))
            .and_then(|path| {
                SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(path), None).ok()
            })
        {
            let _ = dialog.SetFolder(&start);
        }
        // Cancelling is an error here, and ends the pick.
        dialog.Show(Some(HWND(owner as *mut _)))?;
        let raw = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        path.map_err(|_| E_FAIL.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, is_folder: bool) -> FolderItem {
        FolderItem {
            path: name.into(),
            name: name.into(),
            is_folder,
            icon: None,
        }
    }

    #[test]
    fn a_file_dialog_opens_where_the_current_file_is_and_ignores_uris() {
        let file = Pick::File { apps: "", all: "" };
        assert_eq!(
            start_folder(r"C:\Apps\Calendar.lnk", file).as_deref(),
            Some(r"C:\Apps")
        );
        assert_eq!(start_folder("outlookcal:", file), None);
        assert_eq!(start_folder("ms-clock:", file), None);
        assert_eq!(
            start_folder(r"D:\Racc", Pick::Folder).as_deref(),
            Some(r"D:\Racc")
        );
    }

    fn explorer_order(a: &FolderItem, b: &FolderItem) -> std::cmp::Ordering {
        b.is_folder.cmp(&a.is_folder).then_with(|| {
            // SAFETY: Both strings live for the call.
            unsafe { StrCmpLogicalW(&HSTRING::from(&a.name), &HSTRING::from(&b.name)) }.cmp(&0)
        })
    }

    #[test]
    fn explorer_order_should_put_folders_first_then_sort_numbers_by_value() {
        let mut items = [
            item("file10", false),
            item("Zeta", true),
            item("file2", false),
            item("alpha", true),
            item("Beta", false),
        ];
        items.sort_by(explorer_order);
        let names: Vec<&str> = items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["alpha", "Zeta", "Beta", "file2", "file10"]);
    }

    #[test]
    fn list_should_leave_out_hidden_items_and_mark_folders() -> io::Result<()> {
        // SAFETY: The shell needs COM on this test thread.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let root = std::env::temp_dir().join(format!("navalia-folder-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Sub"))?;
        fs::write(root.join("note.txt"), b"x")?;
        fs::write(root.join("hidden.txt"), b"x")?;
        let hidden = HSTRING::from(root.join("hidden.txt").to_string_lossy().as_ref());
        // SAFETY: The path lives for the call.
        unsafe {
            windows::Win32::Storage::FileSystem::SetFileAttributesW(
                &hidden,
                FILE_FLAGS_AND_ATTRIBUTES(FILE_ATTRIBUTE_HIDDEN),
            )?;
        }
        let items = list(&root.to_string_lossy())?;
        let _ = fs::remove_dir_all(&root);
        let found: Vec<(bool, bool)> = items
            .iter()
            .map(|item| (item.is_folder, item.path.ends_with("note.txt")))
            .collect();
        assert_eq!(found, [(true, false), (false, true)]);
        Ok(())
    }
}
