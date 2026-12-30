//! `src/shutdown/detach-swap.c`

use std::ffi::CString;

use sd_basic::errno::{errno_is_device_absent, errno_of};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_info, log_warning_errno};

/// Undoes the escaping of whitespace and backslashes as three octal digits.
fn unmangle(s: &str) -> Vec<u8> {
    let s = s.as_bytes();
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        match s.get(i + 1..i + 4) {
            Some(&[a @ b'0'..=b'7', b @ b'0'..=b'7', c @ b'0'..=b'7']) if s[i] == b'\\' => {
                let digit = |d: u8| d - b'0';
                out.push(digit(a) << 6 | digit(b) << 3 | digit(c));
                i += 4;
            }
            _ => {
                out.push(s[i]);
                i += 1;
            }
        }
    }
    out
}

/// The device or file of a line, unless one of the columns makes no sense, as libmount has it.
fn parse_swaps_line(line: &str) -> Option<Vec<u8>> {
    let mut columns = line.split([' ', '\t']).filter(|c| !c.is_empty());
    let mut source = unmangle(columns.next()?);
    if let Some(name) = source.strip_suffix(b" (deleted)") {
        source = name.to_vec();
    }
    let _type = columns.next()?;
    let _size: u64 = columns.next()?.parse().ok()?;
    let _used: u64 = columns.next()?.parse().ok()?;
    let _priority: i32 = columns.next()?.parse().ok()?;
    Some(source)
}

/// The names of the swap devices and files, the last one first.
fn swap_list_get(swaps: Option<&str>) -> Result<Vec<CString>> {
    let swaps = swaps.unwrap_or("/proc/swaps");
    let text = match std::fs::read(swaps).map_err(|e| errno_of(&e)) {
        Ok(text) => text,
        Err(Errno::ENOENT) => return Ok(Vec::new()), // No /proc/swaps is fine.
        Err(e) => return Err(log_error_errno!(e, "Failed to parse {swaps}")),
    };
    Ok(String::from_utf8_lossy(&text)
        .lines()
        .filter(|l| !l.starts_with("Filename\t"))
        .filter_map(parse_swaps_line)
        .filter_map(|source| CString::new(source).ok())
        .rev()
        .collect())
}

fn swap_points_list_off(list: Vec<CString>, changed: &mut bool) -> usize {
    let mut n_failed = 0;
    for path in list {
        let name = path.to_string_lossy();
        log_info!("Deactivating swap {name}.");
        // SAFETY: a terminated string that lives as long as the call.
        match Errno::result(unsafe { libc::swapoff(path.as_ptr()) }) {
            Ok(_) => *changed = true,
            Err(e) if errno_is_device_absent(e) => {
                log_debug_errno!(
                    e,
                    "Tried to deactivate swap '{name}', but swap disappeared by now, ignoring"
                );
            }
            Err(e) => {
                log_warning_errno!(e, "Could not deactivate swap {name}");
                n_failed += 1;
            }
        }
    }
    n_failed
}

/// Returns how many are left.
pub fn swapoff_all(changed: &mut bool) -> Result<usize> {
    Ok(swap_points_list_off(swap_list_get(None)?, changed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The file of upstream's test-umount.c, test/test-umount/example.swaps.
    const EXAMPLE: &str = include_str!("testdata/example.swaps");

    #[test]
    fn swap_list() {
        let dir = std::env::temp_dir().join(format!("shutdown-swaps-{}", std::process::id()));
        std::fs::write(&dir, EXAMPLE).unwrap();
        let l = swap_list_get(dir.to_str()).unwrap();
        std::fs::remove_file(&dir).unwrap();
        // The line whose name has a space that is not escaped has no number where one is due.
        assert_eq!(l, [c"/some/swapfile".to_owned(), c"/dev/dm-2".to_owned()]);

        swap_list_get(None).unwrap();
        assert!(swap_list_get(Some("/does/not/exist")).unwrap().is_empty());
    }

    /// `tabfiles-parse-swaps` of util-linux' tests, as far as it is about names
    #[test]
    #[ignore = "needs $UTIL_LINUX_TESTS"]
    fn swap_list_of_util_linux() {
        let tests = std::env::var("UTIL_LINUX_TESTS").unwrap() + "/src/tests";
        let l = swap_list_get(Some(&format!("{tests}/ts/libmount/files/swaps"))).unwrap();
        let expected = format!("{tests}/expected/libmount/tabfiles-parse-swaps");
        let expected = std::fs::read_to_string(expected).unwrap();
        let sources = expected.lines().filter_map(|l| l.strip_prefix("source: "));
        let sources: Vec<_> = sources.map(|s| CString::new(s).unwrap()).collect();
        assert_eq!(sources.len(), 3);
        assert!(l.iter().rev().eq(&sources), "{l:?}");
    }

    #[test]
    fn deleted_and_escaped_names() {
        let source = |l| parse_swaps_line(l).map(|s| String::from_utf8(s).unwrap());
        assert_eq!(
            source("/a\\040b\\040(deleted) file\t\t\t1024\t\t0\t\t-2").as_deref(),
            Some("/a b")
        );
        assert_eq!(source("/a file 1024 0"), None);
        assert_eq!(source("/a file 1024 0 high"), None);
        assert_eq!(source(""), None);
    }
}
