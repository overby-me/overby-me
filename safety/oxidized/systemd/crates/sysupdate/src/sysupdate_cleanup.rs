//! `src/sysupdate/sysupdate-cleanup.c`: the "installdb", a database of all directories and patterns we ever installed
//! something for. With it we find files that belonged to a transfer which is gone, or does not own them any more.
//!
//! For each component it is a directory of symlinks. The target of a symlink is the directory of the transfer, "/./" and
//! the pattern, and its name is the SHA256 hash of the target:
//!
//! ```text
//! /var/lib/systemd/sysupdate/
//! └── installdb.foo/
//!     ├── 8cbee6aa38b98811598118ebbc0eb4c1b7e479e7bfa4312c0b36edc765d1733b → /var/lib/machines/./image_@v.raw
//!     └── 042266dec8deae09c1e75f3d015734513b75a1daa38b4173c907b5345cf4ed41 → /var/lib/machines/./image_@v.efi
//! ```
//!
//! The cleanup looks for files that match the entries. If no transfer owns them any more they are deleted, and an entry
//! is deleted together with the last file that matches it.

use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;
use nix::unistd::{UnlinkatFlags, unlinkat};

use sd_basic::chase::{ChaseFlags, chase_and_open};
use sd_basic::dirent_util::Dirent;
use sd_basic::fs_util::{readlinkat_malloc, symlinkat_idempotent};
use sd_basic::path_util::{
    PathStartsWithFlags, empty_or_root, path_equal, path_is_absolute, path_is_normalized,
    path_join, path_startswith_full,
};
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::rm_rf::{RemoveFlags, rm_rf_child};
use sd_basic::sha256::sha256_direct_hex;
use sd_basic::string_util::strna;
use sd_basic::strv::strv_sort_uniq;
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_info, log_notice, log_warning_errno,
};
use sd_shared::log_error_synthetic;

use crate::sysupdate::Context;
use crate::sysupdate_pattern::{PatternMatch, pattern_match, pattern_match_many};
use crate::sysupdate_util::component_name_valid;

const RESOURCE_FLAGS: RecurseDirFlags = RecurseDirFlags::ENSURE_TYPE
    .union(RecurseDirFlags::MUST_BE_DIRECTORY)
    .union(RecurseDirFlags::MUST_BE_REGULAR);

/// `RET_GATHER()`: keeps the first error.
pub(crate) fn ret_gather(ret: &mut Result, r: Result) {
    if ret.is_ok() {
        *ret = r;
    }
}

/// Returns whether there is a database, which is always the case with `make`.
fn context_installdb_acquire_fd(c: &mut Context, make: bool) -> Result<bool> {
    if c.installdb_fd.is_some() {
        return Ok(true);
    }
    let p = match &c.component {
        Some(component) => format!("/var/lib/systemd/sysupdate/installdb.{component}"),
        None => "/var/lib/systemd/sysupdate/installdb".to_string(),
    };
    let mut flags = ChaseFlags::MUST_BE_DIRECTORY | ChaseFlags::PREFIX_ROOT;
    let mut open_flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    if make {
        flags |= ChaseFlags::MKDIR_0755;
        open_flags |= OFlag::O_CREAT;
    }
    match chase_and_open(&p, c.root.as_deref(), flags, open_flags) {
        Ok(fd) => c.installdb_fd = Some(fd),
        Err(Errno::ENOENT) if !make => return Ok(false),
        Err(e) => {
            let root = c.root.as_deref().filter(|r| !empty_or_root(Some(r)));
            return Err(log_error_errno!(
                e,
                "Failed to open install database '{}{p}'",
                root.unwrap_or_default()
            ));
        }
    }
    Ok(true)
}

/// Name and target of the symlink. The latter looks like a path, but is one with a pattern behind it.
fn installdb_make_names(path: &str, pattern: &str) -> (String, String) {
    let s = format!("{path}/./{pattern}");
    (sha256_direct_hex(&s), s)
}

fn context_root_relative_path<'a>(c: &Context, path: &'a str) -> Option<&'a str> {
    let Some(root) = c.root.as_deref() else {
        return Some(path);
    };
    path_startswith_full(path, root, PathStartsWithFlags::RETURN_LEADING_SLASH)
        // There is no leading slash to return if both are the same.
        .or_else(|| path_equal(path, root).then_some("/"))
}

/// Called whenever we install a new file.
pub fn context_installdb_record(c: &mut Context, path: &str, patterns: &[String]) -> Result {
    if patterns.is_empty() {
        return Ok(());
    }
    let Some(p) = context_root_relative_path(c, path) else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Resolved resource path '{path}' is not below root '{}'.",
            c.root.as_deref().unwrap_or_default()
        ));
    };
    context_installdb_acquire_fd(c, true)?;
    let fd = c.installdb_fd.as_ref().ok_or(Errno::EBADF)?;

    let mut ret = Ok(());
    for pattern in patterns {
        let (key, value) = installdb_make_names(p, pattern);
        let r = symlinkat_idempotent(&value, fd.as_fd(), &key, false).map_err(|e| {
            log_warning_errno!(
                e,
                "Failed to add '{pattern}' in '{path}' entry to install database"
            )
        });
        ret_gather(&mut ret, r);
    }
    ret
}

/// Whether there is a transfer for the directory `path` that has a pattern for `relpath`.
fn context_is_path_currently_owned(c: &Context, path: &str, relpath: &str) -> Result<bool> {
    for t in &c.transfers {
        if !t.target.resource_type.is_filesystem() {
            continue;
        }
        let Some(target_path) = context_root_relative_path(c, t.target.path()) else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Resolved target path '{}' is not below root '{}'.",
                t.target.path(),
                c.root.as_deref().unwrap_or_default()
            ));
        };
        if !path_equal(target_path, path) {
            continue;
        }
        let matched = pattern_match_many(&t.target.patterns, relpath).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to match patterns '{}' against '{relpath}'",
                t.target.patterns.join("', '")
            )
        })?;
        if matched != PatternMatch::No {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `path` is what was configured, `relpath` where we are below it. Returns whether something matches that has an owner, so
/// that the entry of the database has to stay.
fn context_installdb_process_directory(
    c: &Context,
    path: &str,
    relpath: Option<&str>,
    dir_fd: BorrowedFd<'_>,
    entries: &[Dirent],
    pattern: &str,
) -> Result<bool> {
    let mut ret = Ok(());
    let mut keep_installdb = false;
    for d in entries {
        let Some(name) = d.name() else {
            // Patterns are text, and do not match such a name.
            continue;
        };
        let p = match relpath {
            Some(relpath) => path_join(&[relpath, name]),
            None => name.to_string(),
        };

        match pattern_match(pattern, &p) {
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to match pattern '{pattern}' against '{p}', ignoring"
                );
                continue;
            }
            Ok(PatternMatch::No) => continue,
            Ok(PatternMatch::Retry) => {
                // It might match in a subdirectory.
                if d.kind != libc::DT_DIR {
                    continue;
                }
                match process_subdirectory(c, path, &p, dir_fd, name, pattern) {
                    Ok(keep) => keep_installdb |= keep,
                    Err(e) => ret_gather(&mut ret, Err(e)),
                }
                continue;
            }
            Ok(PatternMatch::Yes(_) | PatternMatch::YesAndRetry(_)) => {}
        }

        if context_is_path_currently_owned(c, path, &p)? {
            log_debug!("Path '{p}' is owned by current transfer files, keeping.");
            keep_installdb = true;
            continue;
        }

        let flags = RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME | RemoveFlags::CHMOD;
        match rm_rf_child(dir_fd, name, flags) {
            Ok(_) => log_info!(
                "Successfully removed '{p}' which is no longer owned by any transfer files."
            ),
            Err(Errno::ENOENT) => {}
            Err(e) => {
                let e = log_warning_errno!(
                    e,
                    "Failed to remove '{p}' which is no longer owned by any transfer files"
                );
                ret_gather(&mut ret, Err(e));
            }
        }
    }
    ret.map(|()| keep_installdb)
}

fn process_subdirectory(
    c: &Context,
    path: &str,
    p: &str,
    dir_fd: BorrowedFd<'_>,
    name: &str,
    pattern: &str,
) -> Result<bool> {
    let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let subdir_fd = match openat(dir_fd, name, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok(false),
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "Failed to open directory '{p}', skipping"
            ));
        }
    };
    let entries = readdir_all(subdir_fd.as_fd(), RESOURCE_FLAGS)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate resource path '{p}'"))?;
    context_installdb_process_directory(c, path, Some(p), subdir_fd.as_fd(), &entries, pattern)
}

/// Returns whether to keep the entry.
fn context_installdb_process_entry(c: &Context, key: &str, value: &str) -> Result<bool> {
    if key != sha256_direct_hex(value) {
        log_notice!("Invalid hash of install database entry '{key}' → '{value}', expunging.");
        return Ok(false);
    }
    let Some((path, pattern)) = value.split_once("/./") else {
        log_notice!("Malformed install database entry '{key}' → '{value}', expunging.");
        return Ok(false);
    };
    if !path_is_absolute(path) || !path_is_normalized(path) {
        log_notice!(
            "Install database path '{path}' of entry '{key}' → '{value}' is invalid, expunging database entry."
        );
        return Ok(false);
    }

    // Whoever wrote the entry had resolved the path. If there is a symlink now, something is fishy.
    let flags =
        ChaseFlags::MUST_BE_DIRECTORY | ChaseFlags::PREFIX_ROOT | ChaseFlags::PROHIBIT_SYMLINKS;
    let open_flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let dir_fd = match chase_and_open(path, c.root.as_deref(), flags, open_flags) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => {
            log_debug!("Install database path '{path}' does not exist, expunging database entry.");
            return Ok(false);
        }
        Err(e) => {
            return Err(log_error_errno!(e, "Failed to open resource path '{path}'"));
        }
    };
    let entries = readdir_all(dir_fd.as_fd(), RESOURCE_FLAGS)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate resource path '{path}'"))?;
    context_installdb_process_directory(c, path, None, dir_fd.as_fd(), &entries, pattern)
}

pub fn installdb_cleanup_component(c: &mut Context) -> Result {
    if !context_installdb_acquire_fd(c, false)? {
        log_debug!(
            "Not cleaning up component '{}', install database is empty.",
            strna(c.component.as_deref())
        );
        return Ok(());
    }
    let fd = c.installdb_fd.as_ref().ok_or(Errno::EBADF)?.as_fd();
    let entries = readdir_all(
        fd,
        RecurseDirFlags::ENSURE_TYPE | RecurseDirFlags::MUST_BE_SYMLINK,
    )
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to enumerate install database for component '{}'",
            strna(c.component.as_deref())
        )
    })?;

    let mut ret = Ok(());
    for d in entries {
        let name = d.name.to_string_lossy();
        let value = match readlinkat_malloc(fd, &name) {
            Ok(value) => value,
            Err(Errno::ENOENT) => continue,
            Err(e) => {
                log_warning_errno!(e, "Failed to read symlink '{name}', ignoring");
                continue;
            }
        };
        match context_installdb_process_entry(c, &name, &value) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => {
                ret_gather(&mut ret, Err(e));
                continue;
            }
        }
        match unlinkat(fd, d.name.as_c_str(), UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => {
                let e = log_warning_errno!(e, "Failed to remove install database entry '{name}'");
                ret_gather(&mut ret, Err(e));
            }
        }
    }
    ret
}

/// The components that have a database.
pub fn installdb_list_components(c: &Context) -> Result<Vec<String>> {
    let dir_fd = match chase_and_open(
        "/var/lib/systemd/sysupdate",
        c.root.as_deref(),
        ChaseFlags::MUST_BE_DIRECTORY | ChaseFlags::PREFIX_ROOT,
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
    ) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok(Vec::new()),
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to open '/var/lib/systemd/sysupdate/'"
            ));
        }
    };
    let entries = readdir_all(
        dir_fd.as_fd(),
        RecurseDirFlags::ENSURE_TYPE | RecurseDirFlags::MUST_BE_DIRECTORY,
    )
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to enumerate installdb directory '/var/lib/systemd/sysupdate/'"
        )
    })?;
    let mut l: Vec<String> = entries
        .iter()
        .filter_map(|d| d.name()?.strip_prefix("installdb."))
        .filter(|name| component_name_valid(name))
        .map(str::to_string)
        .collect();
    strv_sort_uniq(&mut l);
    Ok(l)
}
