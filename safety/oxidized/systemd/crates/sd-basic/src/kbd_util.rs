//! `src/shared/kbd-util.c`.

use std::collections::BTreeSet;

use crate::env_util::getenv_path_list;
use crate::errno::{Errno, Result, errno_is_resource};
use crate::fd_util::AT_FDCWD;
use crate::recurse_dir::{RecurseDirEvent, RecurseDirFlags, RecurseDirResult, recurse_dir_at};
use crate::string_util::{StringSafeFlags, endswith_set, string_is_safe};
use crate::strv::strv_new;

const KBD_KEYMAP_DIRS: [&str; 3] = [
    "/usr/share/keymaps/",
    "/usr/share/kbd/keymaps/",
    "/usr/lib/kbd/keymaps/",
];

/// `$SYSTEMD_KEYMAP_DIRECTORIES`, or the usual ones.
pub fn keymap_directories() -> Vec<String> {
    getenv_path_list("SYSTEMD_KEYMAP_DIRECTORIES").unwrap_or_else(|_| strv_new(KBD_KEYMAP_DIRS))
}

/// Calls `f` with the names of all keymaps below the directory, until it returns true.
fn find_keymap(dir: &str, mut f: impl FnMut(&str) -> bool) -> Result<bool> {
    let mut found = false;
    recurse_dir_at(
        AT_FDCWD,
        Some(dir),
        0,
        None,
        RecurseDirFlags::IGNORE_DOT | RecurseDirFlags::ENSURE_TYPE,
        &mut |event, item| {
            if event == RecurseDirEvent::Entry
                && let Some(de) = item.de
                && matches!(de.kind, libc::DT_REG | libc::DT_LNK)
                && let Ok(name) = de.name.to_str()
                && let Some(stem) = endswith_set(name, &[".map", ".map.gz", ".kmap", ".kmap.gz"])
                && f(stem)
            {
                found = true;
                return Ok(RecurseDirResult::Stop);
            }
            Ok(RecurseDirResult::Continue)
        },
    )?;
    Ok(found)
}

/// All installed keymaps, sorted. `ENOENT` if there are none.
pub fn get_keymaps() -> Result<Vec<String>> {
    let mut keymaps = BTreeSet::new();
    for dir in keymap_directories() {
        let r = find_keymap(&dir, |name| {
            if keymap_is_valid(name) {
                keymaps.insert(name.to_owned());
            }
            false
        });
        match r {
            Ok(_) | Err(Errno::ENOENT) => {}
            Err(e) if errno_is_resource(e) => {
                return Err(log_warning_errno!(
                    e,
                    "Failed to read keymap list from {dir}"
                ));
            }
            Err(e) => {
                log_debug_errno!(e, "Failed to read keymap list from {dir}, ignoring");
            }
        }
    }
    if keymaps.is_empty() {
        return Err(Errno::ENOENT);
    }
    Ok(keymaps.into_iter().collect())
}

pub fn keymap_is_valid(name: &str) -> bool {
    string_is_safe(name, StringSafeFlags::FILENAME) && name.len() < 128
}

pub fn keymap_exists(name: &str) -> Result<bool> {
    if !keymap_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    for dir in keymap_directories() {
        match find_keymap(&dir, |n| n == name) {
            Ok(true) => return Ok(true),
            Ok(false) | Err(Errno::ENOENT) => {}
            Err(e) if errno_is_resource(e) => return Err(e),
            Err(e) => {
                log_debug_errno!(e, "Failed to read keymap list from {dir}, ignoring");
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    // From `src/test/test-kbd-util.c`.
    #[test]
    fn test_get_keymaps() {
        for m in get_keymaps().unwrap_or_default() {
            assert_eq!(keymap_exists(&m), Ok(true), "{m}");
        }
        assert_eq!(keymap_exists("nosuchkeymap"), Ok(false));
        assert_eq!(keymap_exists("a/b"), Err(Errno::EINVAL));
    }

    #[test]
    fn test_find_keymap() {
        let dir = std::env::temp_dir().join(format!("test-kbd-util.{}", std::process::id()));
        std::fs::create_dir_all(dir.join("i386/qwerty")).unwrap();
        for name in [
            "i386/qwerty/us.map.gz",
            "i386/de.kmap",
            "README",
            "i386/.hidden.map",
        ] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        let path = dir.to_str().unwrap();
        let mut names = Vec::new();
        assert_eq!(
            find_keymap(path, |n| {
                names.push(n.to_owned());
                false
            }),
            Ok(false)
        );
        names.sort();
        assert_eq!(names, ["de", "us"]);
        assert_eq!(find_keymap(path, |n| n == "us"), Ok(true));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(find_keymap(path, |_| true), Err(Errno::ENOENT));
    }
}
