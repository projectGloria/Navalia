use std::{fs, mem::size_of, path::Path};

use thiserror::Error;
use windows::{
    Win32::{
        Foundation::{FreeLibrary, HMODULE, HWND, LPARAM, PROPERTYKEY, S_OK, SIZE, WPARAM},
        Graphics::Gdi::{
            BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC,
            GetDIBits, GetObjectW, HBITMAP, ReleaseDC,
        },
        System::LibraryLoader::{
            EnumResourceNamesW, FindResourceW, LOAD_LIBRARY_AS_DATAFILE,
            LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW, LoadResource, LockResource,
            SizeofResource,
        },
        UI::{
            Shell::{
                IShellItem, IShellItem2, IShellItemImageFactory, SHCreateItemFromParsingName,
                SHDefExtractIconW, SIIGBF_ICONONLY,
            },
            WindowsAndMessaging::{
                DestroyIcon, GCLP_HICON, GCLP_HICONSM, GetClassLongPtrW, GetIconInfo,
                GetIconInfoExW, HICON, ICON_BIG, ICON_SMALL, ICONINFO, ICONINFOEXW, IsWindow,
                SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_GETICON,
            },
        },
    },
    core::{BOOL, GUID, HSTRING, Interface, PCWSTR},
};

#[derive(Debug, Error)]
pub enum IconError {
    #[error("the shell could not build the icon for `{name}`")]
    Shell {
        name: String,
        #[source]
        source: windows::core::Error,
    },
    #[error("could not read icon pixels for `{0}`")]
    Pixels(String),
}

/// Square BGRA icon with premultiplied alpha and top-to-bottom rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IconImage {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        // SAFETY: This HBITMAP is owned by us (returned by GetImage or
        // GetIconInfo) and is not used afterward.
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}

struct OwnedIcon(HICON);

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        // SAFETY: This HICON is owned by us (extracted from a file) and is not used afterward.
        unsafe {
            let _ = DestroyIcon(self.0);
        }
    }
}

pub fn load_icon(parsing_name: &str, size: u32) -> Result<IconImage, IconError> {
    // A program's icon comes from its own resources, as on the taskbar. The
    // shell's image factory gives a blank page instead for some valid icons:
    // one whose small sizes are PNG images, as some Electron tools write.
    if crate::tracker::is_program(parsing_name)
        && let Some(icon) = program_icon(parsing_name, size)
    {
        return Ok(icon);
    }
    // A Store app's logo as its taskbar button shows it, without its tile.
    if let Some(icon) = packaged_icon(parsing_name, size, crate::system::uses_light_theme()) {
        return Ok(icon);
    }

    let shell_error = |source| IconError::Shell {
        name: parsing_name.to_owned(),
        source,
    };
    let side = size as i32;

    // SAFETY: The strings and structures passed to each call remain alive for its duration.
    let bitmap = unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(parsing_name), None).map_err(shell_error)?;
        OwnedBitmap(
            factory
                .GetImage(SIZE { cx: side, cy: side }, SIIGBF_ICONONLY)
                .map_err(shell_error)?,
        )
    };

    read_pixels(&bitmap).ok_or_else(|| IconError::Pixels(parsing_name.to_owned()))
}

/// `System.Tile.SmallLogoPath`: a Store app's small logo, relative to its
/// package folder (`Assets\\AppList.png`).
const SMALL_LOGO: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x86d4_0b4d_9069_443c_819a_2a54_090d_ccec),
    pid: 2,
};
/// `System.AppUserModel.PackageInstallPath`: a Store app's package folder.
const PACKAGE_FOLDER: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9f4c_2855_9f79_4b39_a8d0_e1d4_2de1_d5f3),
    pid: 15,
};

/// A Store app's logo without the tile behind it, as its taskbar button
/// shows it (issue #73): the package's `<logo>.targetsize-N_altform-unplated
/// .png`, its `lightunplated` form on a light taskbar. Windows 10's shell
/// gives the Start tile instead, the logo on a square of the app's colour.
/// `None` when the package has no such logo; the shell's image is used then.
fn packaged_icon(parsing_name: &str, size: u32, light: bool) -> Option<IconImage> {
    parsing_name.strip_prefix(crate::tracker::APPS_FOLDER)?;
    // SAFETY: Shell item and property reads; the strings are freed by the
    // helper below.
    let (folder, logo) = unsafe {
        let item: IShellItem2 =
            SHCreateItemFromParsingName(&HSTRING::from(parsing_name), None).ok()?;
        (
            string_property(&item, &PACKAGE_FOLDER)?,
            string_property(&item, &SMALL_LOGO)?,
        )
    };
    let logo = Path::new(&folder).join(logo);
    let names: Vec<String> = fs::read_dir(logo.parent()?)
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    let stem = logo.file_stem()?.to_str()?;
    let chosen = light
        .then(|| unplated_logo(&names, stem, "lightunplated", size))
        .flatten()
        .or_else(|| unplated_logo(&names, stem, "unplated", size))?;
    let bytes = fs::read(logo.with_file_name(chosen)).ok()?;
    crate::imagery::decode(&bytes, size, 4096 * 4096)
}

/// Of `names` (files beside the logo), the `form` of `stem` closest to `size`:
/// the smallest at least as large, or else the largest.
fn unplated_logo<'a>(names: &'a [String], stem: &str, form: &str, size: u32) -> Option<&'a String> {
    let prefix = format!("{}.targetsize-", stem.to_lowercase());
    let suffix = format!("_altform-{form}.png");
    let sized = names.iter().filter_map(|name| {
        let lower = name.to_lowercase();
        let target: u32 = lower
            .strip_prefix(&prefix)?
            .strip_suffix(&suffix)?
            .parse()
            .ok()?;
        Some((target, name))
    });
    let (larger, smaller): (Vec<_>, Vec<_>) = sized.partition(|(target, _)| *target >= size);
    larger
        .into_iter()
        .min_by_key(|(target, _)| *target)
        .or_else(|| smaller.into_iter().max_by_key(|(target, _)| *target))
        .map(|(_, name)| name)
}

/// A string property of a shell item.
///
/// # Safety
/// `item` must be a live shell item.
unsafe fn string_property(item: &IShellItem2, key: &PROPERTYKEY) -> Option<String> {
    // SAFETY: The returned string is allocated by COM and freed here.
    unsafe {
        let value = item.GetString(key).ok()?;
        let text = value.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(value.0.cast()));
        text.filter(|text| !text.is_empty())
    }
}

/// The icon of a shell item (a file, a folder, a known folder) at `size`
/// pixels, as Explorer shows it.
#[must_use]
pub fn item_icon(item: &IShellItem, size: u32) -> Option<IconImage> {
    let side = size as i32;
    // SAFETY: The factory is the item's own; the bitmap is owned from here.
    let bitmap = unsafe {
        let factory: IShellItemImageFactory = item.cast().ok()?;
        OwnedBitmap(
            factory
                .GetImage(SIZE { cx: side, cy: side }, SIIGBF_ICONONLY)
                .ok()?,
        )
    };
    read_pixels(&bitmap)
}

/// The first icon in a program's resources at `size` pixels; `None` when the
/// program has none, and the shell gives Windows' generic program icon.
fn program_icon(path: &str, size: u32) -> Option<IconImage> {
    icon_at(path, 0, size)
}

/// The icon at an icon location (`file,index`, as the registry writes them)
/// at `size` pixels. A negative `index` is a resource id, as in `DefaultIcon`.
pub fn load_icon_at(path: &str, index: i32, size: u32) -> Result<IconImage, IconError> {
    icon_at(path, index, size).ok_or_else(|| IconError::Pixels(format!("{path},{index}")))
}

fn icon_at(path: &str, index: i32, size: u32) -> Option<IconImage> {
    let mut icon = HICON::default();
    // SAFETY: The path lives for the call, which writes one icon handle we own.
    let result =
        unsafe { SHDefExtractIconW(&HSTRING::from(path), index, 0, Some(&mut icon), None, size) };
    // S_FALSE: the file has no icon.
    if result != S_OK || icon.is_invalid() {
        return None;
    }
    let icon = OwnedIcon(icon);
    icon_image(icon.0)
}

/// Icon groups in a program's resources (`RT_GROUP_ICON`).
const ICON_GROUP: PCWSTR = PCWSTR(14 as *const u16);

/// The width of the largest image of the icon at `index` of `path` (an icon
/// file, or a program's resources; a negative `index` is a resource id).
/// `None` when it cannot be told, for example for a Windows program whose
/// icons are kept in a separate `.mun` file.
fn largest_frame(path: &str, index: i32) -> Option<u32> {
    if Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("ico"))
    {
        return largest_in_directory(&fs::read(path).ok()?, 16);
    }

    struct Search {
        skip: i32,
        found: Option<u32>,
    }
    unsafe extern "system" fn visit(
        module: HMODULE,
        _kind: PCWSTR,
        name: PCWSTR,
        search: isize,
    ) -> BOOL {
        // SAFETY: `search` is the `Search` passed below, alive during the
        // enumeration; the module and the name are the enumeration's own.
        unsafe {
            let search = &mut *(search as *mut Search);
            if search.skip == 0 {
                search.found = group_frame(module, name);
                return false.into();
            }
            search.skip -= 1;
        }
        true.into()
    }

    let mut search = Search {
        skip: index,
        found: None,
    };
    // SAFETY: The file is mapped as data, never run, and freed after its last use.
    unsafe {
        let module = LoadLibraryExW(
            &HSTRING::from(path),
            None,
            LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
        )
        .ok()?;
        if index < 0 {
            // A resource id in place of a name, as `MAKEINTRESOURCE` makes.
            let name = PCWSTR(index.unsigned_abs() as usize as *const u16);
            search.found = group_frame(module, name);
        } else {
            // Stopping early is reported as an error; `found` tells.
            let _ = EnumResourceNamesW(
                Some(module),
                ICON_GROUP,
                Some(visit),
                &raw mut search as isize,
            );
        }
        let _ = FreeLibrary(module);
    }
    search.found
}

/// The largest image listed by the icon group `name` of `module`.
///
/// # Safety
/// `module` must be loaded, and `name` a resource name or id.
unsafe fn group_frame(module: HMODULE, name: PCWSTR) -> Option<u32> {
    // SAFETY: The resource's memory lives as long as the module, and its
    // length is the one Windows gives for it.
    unsafe {
        let resource = FindResourceW(Some(module), name, ICON_GROUP);
        if resource.is_invalid() {
            return None;
        }
        let length = SizeofResource(Some(module), resource) as usize;
        let data = LockResource(LoadResource(Some(module), resource).ok()?);
        if data.is_null() {
            return None;
        }
        largest_in_directory(std::slice::from_raw_parts(data.cast(), length), 14)
    }
}

/// The largest width in an icon directory: a header of 6 bytes, then an entry
/// of `entry_size` bytes per image (16 in a file, 14 in resources) beginning
/// with the width, 0 meaning 256.
fn largest_in_directory(bytes: &[u8], entry_size: usize) -> Option<u32> {
    let count = u16::from_le_bytes([*bytes.get(4)?, *bytes.get(5)?]);
    bytes
        .get(6..)?
        .chunks_exact(entry_size)
        .take(count.into())
        .map(|entry| match entry[0] {
            0 => 256,
            width => width.into(),
        })
        .max()
}

/// What a window's own icon means for its app's icon in the dock.
#[derive(Debug)]
pub enum LiveIcon {
    /// Still the icon seen last time, or the window did not answer.
    Unchanged,
    /// The app's usual picture, or none: the dock shows the app's icon. With
    /// the handle seen, 0 for none.
    Own(isize),
    /// Another picture, as ThrottleStop swaps its red and green ones.
    Different(isize, IconImage),
}

/// Compares the icon `hwnd` was given at run time (`WM_SETICON`) with its
/// app's. Many apps set the very icon they have, only smaller (32 pixels), and
/// showing that one made the dock blurry. `known` is the handle seen last time;
/// `own` gives the icon the dock shows for the app.
///
/// Waits for the window's answer and reads files, so never call it on the UI
/// thread. Requires COM to be initialized on the calling thread.
#[must_use]
pub fn live_icon(
    hwnd: isize,
    app_id: &str,
    known: Option<isize>,
    own: impl FnOnce() -> Option<IconImage>,
) -> LiveIcon {
    let Some(handle) = window_icon(hwnd) else {
        return LiveIcon::Unchanged;
    };
    if known == Some(handle) {
        return LiveIcon::Unchanged;
    }
    // As on the Windows taskbar, Store apps show their package's logo, and
    // File Explorer its own icon rather than that of the folder open in it.
    let explorer = Path::new(app_id)
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("explorer.exe"));
    if handle == 0 || explorer || !crate::tracker::is_program(app_id) {
        return LiveIcon::Own(handle);
    }
    let icon = HICON(handle as *mut _);
    let Some(image) = icon_image(icon) else {
        return LiveIcon::Unchanged;
    };
    // The program's image of the same size first: small ones are often drawn
    // with less detail than large ones.
    if program_icon(app_id, image.width).is_some_and(|own| same_picture(&own, &image))
        || own().is_some_and(|own| same_picture(&own, &image))
    {
        return LiveIcon::Own(handle);
    }
    let sharper = sharper_icon(icon, &image);
    LiveIcon::Different(handle, sharper.unwrap_or(image))
}

/// The handle of the icon set on a window at run time; 0 when it has none but
/// its class's, `None` when the window is gone or does not answer.
fn window_icon(hwnd: isize) -> Option<isize> {
    const ANSWER_MS: u32 = 200;
    let window = HWND(hwnd as *mut _);
    // SAFETY: Read-only window/class queries and a bounded-timeout WM_GETICON.
    unsafe {
        if !IsWindow(Some(window)).as_bool() {
            return None;
        }
        let query = |kind: u32| {
            let mut result = 0usize;
            let answered = SendMessageTimeoutW(
                window,
                WM_GETICON,
                WPARAM(kind as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                ANSWER_MS,
                Some(&mut result),
            );
            (answered.0 != 0).then_some(result)
        };
        let mut handle = query(ICON_BIG)?;
        if handle == 0 {
            handle = query(ICON_SMALL)?;
        }
        if handle == GetClassLongPtrW(window, GCLP_HICON)
            || handle == GetClassLongPtrW(window, GCLP_HICONSM)
        {
            handle = 0;
        }
        Some(handle as isize)
    }
}

/// The large version of a window's icon loaded from a program's resources, if
/// there is one with the same picture as `image`.
fn sharper_icon(icon: HICON, image: &IconImage) -> Option<IconImage> {
    const SIDE: u32 = 256;
    let mut info = ICONINFOEXW {
        cbSize: size_of::<ICONINFOEXW>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` has its size set; the two bitmaps created are owned below.
    if !unsafe { GetIconInfoExW(icon, &mut info) }.as_bool() {
        return None;
    }
    let _bitmaps = (OwnedBitmap(info.hbmColor), OwnedBitmap(info.hbmMask));
    if info.wResID == 0 {
        return None;
    }
    let length = info.szModName.iter().position(|&unit| unit == 0)?;
    let module = String::from_utf16(&info.szModName[..length]).ok()?;
    let index = -i32::from(info.wResID);
    if largest_frame(&module, index)? <= image.width {
        return None;
    }
    let large = icon_at(&module, index, SIDE)?;
    let same = same_picture(&large, image)
        || icon_at(&module, index, image.width).is_some_and(|small| same_picture(&small, image));
    same.then_some(large)
}

/// Whether two icons show the same picture, at any size. A few cells of a
/// coarse grid may differ, as edges do between sizes; a changed colour or a
/// status mark differs in more.
fn same_picture(a: &IconImage, b: &IconImage) -> bool {
    const FAR: i32 = 64;
    const FEW: usize = 8;
    const MEAN: i32 = 12;
    let (Some(a), Some(b)) = (coarse(a), coarse(b)) else {
        return false;
    };
    let (mut total, mut far) = (0, 0);
    for (a, b) in a.iter().zip(&b) {
        let difference = a.iter().zip(b).map(|(a, b)| (a - b).abs());
        total += difference.clone().sum::<i32>();
        far += usize::from(difference.max() > Some(FAR));
    }
    far <= FEW && total <= MEAN * 4 * a.len() as i32
}

/// The mean colour of each cell of a 16 by 16 grid over `image`.
fn coarse(image: &IconImage) -> Option<Vec<[i32; 4]>> {
    const CELLS: usize = 16;
    let (width, height) = (image.width as usize, image.height as usize);
    let pixels = image.bgra.as_chunks::<4>().0;
    if width == 0 || height == 0 || pixels.len() != width * height {
        return None;
    }
    let span = |cell: usize, length: usize| {
        let start = cell * length / CELLS;
        start..((cell + 1) * length / CELLS).max(start + 1)
    };
    let mut cells = Vec::with_capacity(CELLS * CELLS);
    for row in 0..CELLS {
        for column in 0..CELLS {
            let mut sum = [0i32; 4];
            let mut count = 0;
            for y in span(row, height) {
                for pixel in &pixels[y * width..][span(column, width)] {
                    for (sum, &channel) in sum.iter_mut().zip(pixel) {
                        *sum += i32::from(channel);
                    }
                    count += 1;
                }
            }
            cells.push(sum.map(|sum| sum / count));
        }
    }
    Some(cells)
}

/// The pixels of `icon`, premultiplied; `None` only if the icon cannot be read.
/// The caller keeps the icon and destroys it.
#[must_use]
pub fn icon_image(icon: HICON) -> Option<IconImage> {
    let mut info = ICONINFO::default();
    // SAFETY: The caller passes a valid icon; GetIconInfo creates two
    // bitmaps, owned below.
    unsafe { GetIconInfo(icon, &mut info) }.ok()?;
    let (color, mask) = (OwnedBitmap(info.hbmColor), OwnedBitmap(info.hbmMask));
    if color.0.is_invalid() {
        let (width, height, mask_bits) = read_bits(&mask)?;
        return decode_monochrome_mask(width, height, &mask_bits);
    }
    let (width, height, mut bgra) = read_bits(&color)?;
    if bgra.as_chunks::<4>().0.iter().any(|px| px[3] != 0) {
        premultiply(&mut bgra);
    } else {
        // An icon without alpha: its mask tells which pixels are transparent.
        let (_, _, mask) = read_bits(&mask)?;
        if mask.len() != bgra.len() {
            return None;
        }
        for (px, bit) in bgra
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(mask.as_chunks::<4>().0)
        {
            if bit[0] == 0 {
                px[3] = 255;
            } else {
                *px = [0; 4];
            }
        }
    }
    Some(IconImage {
        width,
        height,
        bgra,
    })
}

/// Decodes a monochrome icon's double-height mask bitmap (top half AND, bottom half XOR)
/// into premultiplied BGRA pixels.
fn decode_monochrome_mask(width: u32, mask_height: u32, mask_bgra: &[u8]) -> Option<IconImage> {
    let height = mask_height / 2;
    if width == 0 || height == 0 {
        return None;
    }
    let half_bytes = (width * height * 4) as usize;
    if mask_bgra.len() < half_bytes * 2 {
        return None;
    }
    let (and_half, xor_half) = mask_bgra.split_at(half_bytes);
    let mut bgra = vec![0u8; half_bytes];
    for ((out, and_px), xor_px) in bgra
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(and_half.as_chunks::<4>().0)
        .zip(xor_half[..half_bytes].as_chunks::<4>().0)
    {
        if and_px[0] == 0 {
            let v = xor_px[0];
            *out = [v, v, v, 255];
        } else if xor_px[0] != 0 {
            *out = [255, 255, 255, 255];
        } else {
            *out = [0, 0, 0, 0];
        }
    }
    Some(IconImage {
        width,
        height,
        bgra,
    })
}

/// Icons keep straight alpha; the dock draws premultiplied pixels.
fn premultiply(bgra: &mut [u8]) {
    for px in bgra.as_chunks_mut::<4>().0 {
        let alpha = u16::from(px[3]);
        for channel in &mut px[..3] {
            *channel = ((u16::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
}

fn read_pixels(bitmap: &OwnedBitmap) -> Option<IconImage> {
    let (width, height, mut bgra) = read_bits(bitmap)?;
    // Legacy icons without an alpha channel have an alpha value of 0 for every pixel.
    if bgra.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
        bgra.as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|px| px[3] = 255);
    }
    Some(IconImage {
        width,
        height,
        bgra,
    })
}

/// The bitmap's pixels as 32-bit BGRA, rows from top to bottom.
fn read_bits(bitmap: &OwnedBitmap) -> Option<(u32, u32, Vec<u8>)> {
    let mut desc = BITMAP::default();
    // SAFETY: `desc` has the size specified in its size field.
    let written = unsafe {
        GetObjectW(
            bitmap.0.into(),
            size_of::<BITMAP>() as i32,
            Some((&raw mut desc).cast()),
        )
    };
    if written == 0 || desc.bmWidth <= 0 || desc.bmHeight <= 0 {
        return None;
    }
    let (width, height) = (desc.bmWidth as u32, desc.bmHeight as u32);

    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: desc.bmWidth,
            // A negative height specifies top-down rows.
            biHeight: -desc.bmHeight,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bgra = vec![0u8; (width * height * 4) as usize];
    // SAFETY: The buffer has `width * height * 4` bytes, the amount GetDIBits writes at 32 bpp.
    let lines = unsafe {
        let dc = GetDC(None);
        let lines = GetDIBits(
            dc,
            bitmap.0,
            0,
            height,
            Some(bgra.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, dc);
        lines
    };
    (lines != 0).then_some((width, height, bgra))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unplated_logo_closest_to_the_size_is_chosen() {
        let names: Vec<String> = [
            "AppList.png",
            "AppList.scale-200.png",
            "AppList.targetsize-16_altform-unplated.png",
            "AppList.targetsize-48_altform-unplated.png",
            "AppList.targetsize-256_altform-unplated.png",
            "AppList.targetsize-256_altform-unplated_contrast-black.png",
            "AppList.targetsize-48_altform-lightunplated.png",
            "applist.targetsize-96_altform-unplated.png",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let pick = |form: &str, size: u32| {
            unplated_logo(&names, "AppList", form, size).map(String::as_str)
        };
        // The smallest at least as large; names compare without case.
        assert_eq!(
            pick("unplated", 64),
            Some("applist.targetsize-96_altform-unplated.png")
        );
        assert_eq!(
            pick("unplated", 48),
            Some("AppList.targetsize-48_altform-unplated.png")
        );
        // None large enough: the largest; contrast variants never.
        assert_eq!(
            pick("unplated", 512),
            Some("AppList.targetsize-256_altform-unplated.png")
        );
        assert_eq!(
            pick("lightunplated", 96),
            Some("AppList.targetsize-48_altform-lightunplated.png")
        );
        // A package without that form: the shell's image instead.
        assert_eq!(unplated_logo(&names, "Other", "unplated", 48), None);
    }

    #[test]
    fn premultiply_should_scale_colors_by_alpha() {
        let mut bgra = [200, 100, 50, 128, 10, 20, 30, 255, 90, 90, 90, 0];
        premultiply(&mut bgra);
        assert_eq!(bgra, [100, 50, 25, 128, 10, 20, 30, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn monochrome_mask_decodes_opaque_transparent_and_xor_pixels() {
        // 2x1 icon -> 2x2 mask: top row AND, bottom row XOR
        // Pixel 0: AND=0, XOR=0 -> black opaque
        // Pixel 1: AND=255, XOR=0 -> transparent
        let mask = [
            0, 0, 0, 255, 255, 255, 255, 255, // AND
            0, 0, 0, 255, 0, 0, 0, 255, // XOR
        ];
        let image = decode_monochrome_mask(2, 2, &mask);
        assert_eq!(
            image,
            Some(IconImage {
                width: 2,
                height: 1,
                bgra: vec![0, 0, 0, 255, 0, 0, 0, 0],
            })
        );
    }

    #[test]
    #[ignore = "Reads a real program's icon; run explicitly"]
    fn program_icon_should_read_an_exe_icon_with_alpha() {
        let notepad = format!(
            r"{}\System32\notepad.exe",
            std::env::var("WINDIR").unwrap_or_default()
        );
        let icon = program_icon(&notepad, 256);
        assert_eq!(
            icon.as_ref().map(|icon| (icon.width, icon.height)),
            Some((256, 256))
        );
        assert!(icon.is_some_and(|icon| icon.bgra.as_chunks::<4>().0.iter().any(|px| px[3] == 0)));
    }
}
