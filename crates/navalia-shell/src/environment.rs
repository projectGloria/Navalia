//! Keeping the dock's own environment current, so the apps it starts inherit it.
//!
//! A process's environment is fixed when it starts, and every program the dock opens inherits
//! the dock's copy. The dock starts at sign-in and runs for days, so without this an installer
//! that adds a folder to `PATH` (winget, npm, an SDK) is invisible to every terminal opened from
//! the dock until the dock restarts, even though one opened from Start or Explorer sees it.
//!
//! Explorer avoids that by rebuilding its environment from the registry when it hears
//! `WM_SETTINGCHANGE("Environment")`. Not every installer sends that broadcast, so the dock
//! instead rebuilds just before each launch: `CreateEnvironmentBlock` reads the machine and user
//! variables (expanded, with the user's `Path` appended to the machine's, the way sign-in does),
//! which costs about a millisecond on a click that is about to start a whole process.

use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Security::{TOKEN_DUPLICATE, TOKEN_QUERY},
        System::{
            Environment::{
                CreateEnvironmentBlock, DestroyEnvironmentBlock, SetEnvironmentVariableW,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::HSTRING,
};

/// Rebuilds this process's environment from the registry, as a fresh sign-in would see it.
///
/// Only variables the registry defines are set; anything else the process carries (set by
/// whatever started it, or by the dock itself) is left as it is. Failure leaves the environment
/// untouched: launching with a stale `PATH` is the behaviour this improves on, not an error.
pub fn refresh() {
    for (name, value) in current_user_block() {
        // SAFETY: Both strings are NUL-terminated and live through the call. The Win32
        // environment is guarded by the process's own lock, so a concurrent reader sees either
        // the old value or the new one.
        unsafe {
            let _ = SetEnvironmentVariableW(&HSTRING::from(name), &HSTRING::from(value));
        }
    }
}

fn current_user_block() -> Vec<(String, String)> {
    // SAFETY: The token handle and the environment block are both released before returning,
    // and the block is only read up to the double NUL that `CreateEnvironmentBlock` guarantees.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut token,
        )
        .is_err()
        {
            return Vec::new();
        }
        let mut block: *mut core::ffi::c_void = core::ptr::null_mut();
        let created = CreateEnvironmentBlock(&mut block, Some(token), false);
        let _ = CloseHandle(token);
        if created.is_err() || block.is_null() {
            return Vec::new();
        }
        let start = block.cast::<u16>();
        let mut len = 0usize;
        while !(*start.add(len) == 0 && *start.add(len + 1) == 0) {
            len += 1;
        }
        let vars = parse_block(core::slice::from_raw_parts(start, len + 1));
        let _ = DestroyEnvironmentBlock(block);
        vars
    }
}

/// Splits a Win32 environment block (`name=value\0name=value\0…`) into pairs.
///
/// Entries whose name starts with `=` are the per-drive working directories cmd.exe keeps
/// (`=C:=C:\Users\you`); they belong to a process, not to the user, and are skipped.
fn parse_block(units: &[u16]) -> Vec<(String, String)> {
    units
        .split(|&unit| unit == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let text = String::from_utf16_lossy(entry);
            let (name, value) = text.split_once('=')?;
            (!name.is_empty()).then(|| (name.to_owned(), value.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    #[test]
    fn a_block_splits_into_named_pairs() {
        let vars = parse_block(&block(
            "=C:=C:\\Users\\you\0Path=C:\\A;C:\\B\0EMPTY=\0OS=Windows_NT\0\0",
        ));
        assert_eq!(
            vars,
            vec![
                ("Path".to_owned(), "C:\\A;C:\\B".to_owned()),
                ("EMPTY".to_owned(), String::new()),
                ("OS".to_owned(), "Windows_NT".to_owned()),
            ]
        );
    }

    #[test]
    fn the_signed_in_users_block_has_an_expanded_path() {
        let vars = current_user_block();
        let path = vars
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("Path"))
            .map(|(_, value)| value.to_lowercase())
            .unwrap_or_default();
        assert!(path.contains("\\system32"), "{path}");
        assert!(!path.contains("%systemroot%"), "{path}");
    }
}
