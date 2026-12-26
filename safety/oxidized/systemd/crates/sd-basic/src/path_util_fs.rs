//! The part of upstream's path-util.c that looks at the file system; re-exported by `path_util`.

use super::*;
use crate::chase::{ChaseFlags, chase};
use crate::extract_word::{ExtractFlags, extract_first_word};
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use std::os::fd::{AsFd, OwnedFd};

/// Resolves symlinks in every entry relative to `root`. Entries that do not exist are kept, ones
/// that fail for another reason or are not absolute (with a root) are dropped.
pub fn path_strv_resolve(l: &mut Vec<String>, root: Option<&str>) {
    let resolve = |s: String| -> Option<String> {
        let Some(root) = root else {
            return match chase(&s, None, ChaseFlags::empty()) {
                Ok(c) => Some(c.path),
                Err(Errno::ENOENT) => Some(s),
                Err(_) => None,
            };
        };
        if !path_is_absolute(&s) {
            log_debug!("Ignoring non-absolute search path '{s}'.");
            return None;
        }
        match chase(&path_join(&[root, &s]), Some(root), ChaseFlags::empty()) {
            Ok(c) => Some(match path_startswith(&c.path, root) {
                Some(x) => format!("/{}", x.trim_start_matches('/')),
                None => s,
            }),
            Err(Errno::ENOENT) => Some(s),
            Err(_) => None,
        }
    };
    *l = std::mem::take(l).into_iter().filter_map(resolve).collect();
}

pub fn path_strv_resolve_uniq(l: &mut Vec<String>, root: Option<&str>) {
    path_strv_resolve(l, root);
    crate::strv::strv_uniq(l);
}

pub fn path_equal_or_inode_same(a: &str, b: &str, flags: i32) -> bool {
    path_equal(a, b) || crate::stat_util::inode_same(a, b, flags).unwrap_or(false)
}

/// Returns the resolved path and an `O_PATH` descriptor.
pub fn open_and_check_executable(name: &str, root: Option<&str>) -> Result<(String, OwnedFd)> {
    // Without a root symlinks are deliberately not resolved: callers see /bin/sleep, not its target.
    let (path, fd) = match root {
        Some(root) => {
            let c = chase(name, Some(root), ChaseFlags::PREFIX_ROOT)?;
            (Some(c.path.clone()), c.into_fd()?)
        }
        // O_PATH, because executables may be executable without being readable.
        None => (
            None,
            nix::fcntl::open(name, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())?,
        ),
    };
    crate::stat_util::fd_verify_regular(fd.as_fd())?;
    match crate::fs_util::access_fd(fd.as_fd(), libc::X_OK) {
        // /proc/ is not mounted.
        Err(Errno::ENOSYS) => {
            nix::unistd::access(
                path.as_deref().unwrap_or(name),
                nix::unistd::AccessFlags::X_OK,
            )?;
        }
        r => r?,
    }
    let path = match path {
        Some(p) => p,
        None => path_simplify(&path_make_absolute_cwd(name)?),
    };
    Ok((path, fd))
}

/// Looks the program up in `exec_search_path`, else in `$PATH` (if allowed) or the default path.
/// Entries we may not access are skipped without being remembered as the error to return.
pub fn find_executable_full(
    name: &str,
    root: Option<&str>,
    exec_search_path: Option<&[String]>,
    use_path_envvar: bool,
) -> Result<(String, OwnedFd)> {
    if is_path(name) {
        return open_and_check_executable(name, root);
    }

    let mut last_error = Errno::ENOENT;
    let mut check = |dir: &str| -> Option<(String, OwnedFd)> {
        if !path_is_absolute(dir) {
            log_debug!("Exec search path '{dir}' isn't absolute, ignoring.");
            return None;
        }
        match open_and_check_executable(&path_join(&[dir, name]), root) {
            Ok(found) => Some(found),
            Err(e) => {
                if e != Errno::EACCES {
                    last_error = e;
                }
                None
            }
        }
    };

    if let Some(l) = exec_search_path {
        return l.iter().find_map(|dir| check(dir)).ok_or(last_error);
    }

    let env = if use_path_envvar {
        std::env::var("PATH").ok()
    } else {
        None
    };
    let mut p = Some(env.as_deref().unwrap_or_else(|| default_path()));
    let flags = ExtractFlags::RELAX | ExtractFlags::DONT_COALESCE_SEPARATORS;
    while let Some(element) = extract_first_word(&mut p, Some(":"), flags)? {
        if let Some(found) = check(&element) {
            return Ok(found);
        }
    }
    Err(last_error)
}

pub fn find_executable(name: &str) -> Result<String> {
    find_executable_full(name, None, None, true).map(|(path, _)| path)
}

/// An fsck that is linked to `true` does not count.
fn executable_is_good(executable: &str) -> Result<bool> {
    let p = match find_executable(executable) {
        Err(Errno::ENOENT) => return Ok(false),
        r => r?,
    };
    match crate::fs_util::readlink_malloc(&p) {
        Err(Errno::EINVAL) => Ok(true),
        Err(e) => Err(e),
        Ok(d) => Ok(!path_in_set(
            &d,
            &["true", "/bin/true", "/usr/bin/true", "/dev/null"],
        )),
    }
}

pub fn fsck_exists() -> Result<bool> {
    executable_is_good("fsck")
}

pub fn fsck_exists_for_fstype(fstype: &str) -> Result<bool> {
    if fstype == "auto" {
        return Err(Errno::EINVAL);
    }
    Ok(fsck_exists()? && executable_is_good(&format!("fsck.{fstype}"))?)
}

/// `None` if the path is empty or is our root directory, however it is spelled.
pub fn empty_or_root_harder_to_null(path: Option<&str>) -> Result<Option<&str>> {
    match path {
        Some(p) if !empty_or_root(path) => Ok((!crate::stat_util::path_is_root(p)?).then_some(p)),
        _ => Ok(None),
    }
}
