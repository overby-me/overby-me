//! `src/basic/os-util.c`: os-release and extension-release files.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::Mode;

use crate::ansi_color::colors_enabled;
use crate::chase::{ChaseFlags, Chased, chase_and_opendirat_full, chaseat, chaseat_prefix_root};
use crate::dirent_util::read_entries;
use crate::env_file::{load_env_file_pairs_fd, parse_env_file_fd};
use crate::env_util::secure_getenv;
use crate::errno::errno_is_not_supported;
use crate::escape::{UnescapeFlags, cunescape};
use crate::fd_util::XAT_FDROOT;
use crate::fs_util::access_nofollow;
use crate::glyph_util::{Glyph, emoji_enabled, glyph};
use crate::path_util::{empty_or_root, filename_is_valid, path_extract_filename_full, path_join};
use crate::stat_util::fd_verify_regular;
use crate::string_util::{endswith_set, string_has_cc};
use crate::time::{USEC_INFINITY, Usec, mktime_or_timegm_usec, now};
use crate::utf8::utf8_is_valid;
use crate::xattr_util::getxattr_at_bool;
use crate::{Errno, Result};

crate::string_table! {
    pub enum ImageClass {
        Machine = "machine",
        Portable = "portable",
        Sysext = "sysext",
        Confext = "confext",
    }
}

impl ImageClass {
    pub const EXTENSIONS: [Self; 2] = [Self::Sysext, Self::Confext];

    /// Where images of this kind have their extension-release files, `None` if they have none.
    fn release_file_directory(self) -> Option<&'static str> {
        match self {
            Self::Sysext => Some("/usr/lib/extension-release.d/"),
            Self::Confext => Some("/etc/extension-release.d/"),
            Self::Machine | Self::Portable => None,
        }
    }
}

/// An extension image, for functions that by default are about the OS itself.
#[derive(Clone, Copy, Debug)]
pub struct Extension<'a> {
    pub image_class: ImageClass,
    pub name: &'a str,
    /// Accept a release file for another name than that of the image, even if the file does not
    /// allow that.
    pub relax_extension_release_check: bool,
}

pub fn image_name_is_valid(s: &str) -> bool {
    // ".#" is for temporary files.
    filename_is_valid(s) && !string_has_cc(s, "") && utf8_is_valid(s) && !s.starts_with(".#")
}

/// The name without image suffix, version and the counters of boot assessment.
pub fn path_extract_image_name(path: &str) -> Result<String> {
    let (name, is_directory) = path_extract_filename_full(path)?;
    let name = if is_directory {
        &name
    } else {
        endswith_set(&name, &[".sysext.raw", ".confext.raw", ".raw"]).unwrap_or(&name)
    };
    let name = name.split(['_', '+']).next().unwrap_or_default();
    if image_name_is_valid(name) {
        Ok(name.to_owned())
    } else {
        Err(Errno::EINVAL)
    }
}

/// Whether there is a release file below `path`. `ENOENT` if not even the directory exists.
pub fn path_is_extension_tree(path: &str, extension: Option<Extension<'_>>) -> Result<bool> {
    access_nofollow(path, libc::F_OK)?;
    found(open_extension_release(Some(path), extension))
}

pub fn path_is_os_tree(path: &str) -> Result<bool> {
    path_is_extension_tree(path, None)
}

pub fn fd_is_os_tree(fd: BorrowedFd<'_>) -> Result<bool> {
    found(open_os_release_at(fd))
}

fn found<T>(r: Result<T>) -> Result<bool> {
    match r.map(|_| true) {
        Err(Errno::ENOENT) => Ok(false),
        r => r,
    }
}

/// Whether the file insists on its name. Assumed if that cannot be determined.
fn extension_release_strict_xattr_value(fd: BorrowedFd<'_>, path: &str) -> bool {
    match getxattr_at_bool(fd, "", "user.extension-release.strict", 0) {
        Err(e) if matches!(e, Errno::ENODATA | Errno::ENOENT) || errno_is_not_supported(e) => {
            crate::log_full_errno_field!(
                crate::log::LOG_DEBUG,
                e,
                "{path} does not have user.extension-release.strict xattr, ignoring."
            );
            true
        }
        Err(e) => {
            crate::log_debug_errno!(
                e,
                "{path}: Failed to read 'user.extension-release.strict' extended attribute from file, ignoring"
            );
            true
        }
        Ok(true) => {
            crate::log_debug!(
                "{path}: 'user.extension-release.strict' attribute is true, ignoring file."
            );
            true
        }
        Ok(false) => {
            crate::log_debug!(
                "{path}: 'user.extension-release.strict' attribute is false{}",
                glyph(Glyph::Ellipsis)
            );
            false
        }
    }
}

fn chase_release(rfd: BorrowedFd<'_>, path: &str) -> Result<(String, OwnedFd)> {
    let Chased { path, fd, .. } = chaseat(rfd, rfd, path, ChaseFlags::empty())?;
    Ok((path, fd.ok_or(Errno::ENOENT)?))
}

/// The path is relative to `rfd`, the descriptor is an `O_PATH` one. `$SYSTEMD_OS_RELEASE`
/// overrides the path.
pub fn open_os_release_at(rfd: BorrowedFd<'_>) -> Result<(String, OwnedFd)> {
    if let Some(e) = secure_getenv("SYSTEMD_OS_RELEASE") {
        return chase_release(rfd, &e);
    }
    match chase_release(rfd, "/etc/os-release") {
        Err(Errno::ENOENT) => chase_release(rfd, "/usr/lib/os-release"),
        r => r,
    }
}

/// Calls the function with the root directory.
fn at_root<T>(root: Option<&str>, f: impl FnOnce(BorrowedFd<'_>) -> Result<T>) -> Result<T> {
    match root {
        Some(r) if !empty_or_root(root) => {
            let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH;
            f(nix::fcntl::open(r, flags, Mode::empty())?.as_fd())
        }
        _ => f(XAT_FDROOT),
    }
}

/// The path includes the root.
pub fn open_os_release(root: Option<&str>) -> Result<(String, OwnedFd)> {
    open_extension_release(root, None)
}

/// If there is no file with the name of the extension, whose file may have been renamed, then any
/// other one will do that allows it. `ENOTUNIQ` if there are several.
pub fn open_extension_release_at(
    rfd: BorrowedFd<'_>,
    extension: Option<Extension<'_>>,
) -> Result<(String, OwnedFd)> {
    let Some(extension) = extension else {
        return open_os_release_at(rfd);
    };
    let name = extension.name;
    let directory = extension
        .image_class
        .release_file_directory()
        .ok_or(Errno::EINVAL)?;
    if !image_name_is_valid(name) {
        crate::log_debug!("The extension name {name} is invalid.");
        return Err(Errno::EINVAL);
    }

    let p = format!("{directory}extension-release.{name}");
    match chase_release(rfd, &p) {
        Err(Errno::ENOENT) => {
            crate::log_debug_errno!(Errno::ENOENT, "Checking for {p}");
        }
        r => {
            crate::log_debug!(
                "Checking for {p}: {}",
                r.as_ref()
                    .map_or_else(|e| crate::errno::strerror(*e), |_| "Success".to_owned())
            );
            return r;
        }
    }

    let (dir_path, mut dir) = chase_and_opendirat_full(rfd, rfd, directory, ChaseFlags::empty())
        .map_err(|e| crate::log_debug_errno!(e, "Cannot open {directory}, ignoring"))?;
    let base_extension = path_extract_image_name(name);
    let mut found = None;
    for de in read_entries(&mut dir)? {
        if !matches!(de.kind, libc::DT_REG | libc::DT_UNKNOWN) {
            continue;
        }
        let Some(file) = de.name() else { continue };
        let Some(image_name) = file.strip_prefix("extension-release.") else {
            continue;
        };
        let path = path_join(&[&dir_path, file]);
        if !image_name_is_valid(image_name) {
            crate::log_debug!("{path} is not a valid release file name, ignoring.");
            continue;
        }
        let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        let fd = nix::fcntl::openat(&dir, file, flags, Mode::empty())
            .map_err(|e| crate::log_debug_errno!(e, "Failed to open release file {path}"))?;
        if let Err(e) = fd_verify_regular(fd.as_fd()) {
            crate::log_debug_errno!(e, "{path} is not a regular file, ignoring");
            continue;
        }
        if !extension.relax_extension_release_check {
            match &base_extension {
                Err(e) => {
                    crate::log_debug_errno!(
                        e,
                        "Failed to extract image name from {name}, ignoring"
                    );
                    continue;
                }
                Ok(base)
                    if image_name != base
                        && extension_release_strict_xattr_value(fd.as_fd(), &path) =>
                {
                    continue;
                }
                Ok(_) => {}
            }
        }
        if found.is_some() {
            return Err(Errno::ENOTUNIQ);
        }
        found = Some((path, fd));
    }
    found.ok_or(Errno::ENOENT)
}

/// Like [`open_extension_release_at`]. The path includes the root.
pub fn open_extension_release(
    root: Option<&str>,
    extension: Option<Extension<'_>>,
) -> Result<(String, OwnedFd)> {
    let (p, fd) = at_root(root, |rfd| open_extension_release_at(rfd, extension))?;
    Ok((chaseat_prefix_root(&p, root)?, fd))
}

/// The values of some fields, `None` for ones that are not there.
pub fn parse_extension_release_at<const N: usize>(
    rfd: BorrowedFd<'_>,
    extension: Option<Extension<'_>>,
    keys: [&str; N],
) -> Result<[Option<String>; N]> {
    let (p, fd) = open_extension_release_at(rfd, extension)?;
    parse_env_file_fd(fd.as_fd(), &p, keys)
}

pub fn parse_extension_release<const N: usize>(
    root: Option<&str>,
    extension: Option<Extension<'_>>,
    keys: [&str; N],
) -> Result<[Option<String>; N]> {
    at_root(root, |rfd| parse_extension_release_at(rfd, extension, keys))
}

pub fn parse_os_release_at<const N: usize>(
    rfd: BorrowedFd<'_>,
    keys: [&str; N],
) -> Result<[Option<String>; N]> {
    parse_extension_release_at(rfd, None, keys)
}

pub fn parse_os_release<const N: usize>(
    root: Option<&str>,
    keys: [&str; N],
) -> Result<[Option<String>; N]> {
    parse_extension_release(root, None, keys)
}

/// All fields, names and values alternate.
pub fn load_extension_release_pairs(
    root: Option<&str>,
    extension: Option<Extension<'_>>,
) -> Result<Vec<String>> {
    let (p, fd) = open_extension_release(root, extension)?;
    load_env_file_pairs_fd(fd.as_fd(), &p)
}

pub fn load_os_release_pairs(root: Option<&str>) -> Result<Vec<String>> {
    load_extension_release_pairs(root, None)
}

/// Assignments of only the four fields with IDs, with their names in lower case.
pub fn load_os_release_pairs_with_prefix(root: Option<&str>, prefix: &str) -> Result<Vec<String>> {
    let pairs = load_os_release_pairs(root)?;
    Ok(pairs
        .as_chunks()
        .0
        .iter()
        .filter(|[name, _]| {
            matches!(
                name.as_str(),
                "ID" | "VERSION_ID" | "BUILD_ID" | "VARIANT_ID"
            )
        })
        .map(|[name, value]| format!("{prefix}{}={value}", name.to_ascii_lowercase()))
        .collect())
}

/// Whether the support for this version of the OS has ended, and when that is. The date is read
/// from os-release if not given.
pub fn os_release_support_ended(support_end: Option<&str>, quiet: bool) -> Result<(bool, Usec)> {
    let level = if quiet {
        crate::log::LOG_DEBUG
    } else {
        crate::log::LOG_WARNING
    };
    let read;
    let support_end = match support_end {
        Some(s) => Some(s),
        None => {
            read = match parse_os_release(None, ["SUPPORT_END"]) {
                Err(Errno::ENOENT) => None,
                Err(e) => {
                    return Err(crate::log_full_errno!(
                        level,
                        e,
                        "Failed to read os-release file, ignoring"
                    ));
                }
                Ok([s]) => s,
            };
            read.as_deref()
        }
    };
    // Empty is the explicit way to say that there is no end.
    let Some(support_end) = support_end.filter(|s| !s.is_empty()) else {
        return Ok((false, USEC_INFINITY));
    };

    // SAFETY: all zeros is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let parsed = std::ffi::CString::new(support_end).is_ok_and(|s| {
        // SAFETY: both strings are terminated, and it writes to nothing but the structure.
        let k = unsafe { libc::strptime(s.as_ptr(), c"%Y-%m-%d".as_ptr(), &raw mut tm) };
        // Null on failure, and otherwise what is left has to be empty.
        std::ptr::eq(k, s.as_ptr().wrapping_add(s.count_bytes()))
    });
    if !parsed {
        crate::log_full!(
            level,
            "Failed to parse SUPPORT_END= from os-release file, ignoring: {support_end}"
        );
        return Err(Errno::EINVAL);
    }
    let eol = mktime_or_timegm_usec(&mut tm, true).map_err(|e| {
        crate::log_full_errno!(
            level,
            e,
            "Failed to convert SUPPORT_END= time from os-release file, ignoring"
        )
    })?;
    Ok((now(libc::CLOCK_REALTIME) > eol, eol))
}

/// What to show of the fields PRETTY_NAME= and NAME=.
pub fn os_release_pretty_name<'a>(pretty_name: Option<&'a str>, name: Option<&'a str>) -> &'a str {
    pretty_name
        .filter(|n| !n.is_empty())
        .or(name.filter(|n| !n.is_empty()))
        .unwrap_or("Linux")
}

/// Undoes the C escapes of FANCY_NAME=. `None` if it is empty or not valid.
pub fn unescape_fancy_name(fancy_name: &str) -> Option<String> {
    if fancy_name.is_empty() {
        return None;
    }
    match cunescape(fancy_name, UnescapeFlags::empty()) {
        Ok(s) if utf8_is_valid(&s) => Some(s),
        Ok(_) | Err(Errno::EILSEQ) => {
            crate::log_debug!("Unescaped FANCY_NAME= string is not valid UTF-8, suppressing.");
            None
        }
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to unescape FANCY_NAME= string, suppressing");
            None
        }
    }
}

/// Whether the terminal can show it.
pub fn use_fancy_name(fancy_name: Option<&str>) -> bool {
    fancy_name
        .is_some_and(|n| !n.is_empty() && colors_enabled() && (emoji_enabled() || n.is_ascii()))
}

#[cfg(test)]
#[path = "tests/os_util.rs"]
mod tests;
