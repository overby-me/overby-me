//! Picks the newest entry of a `.v/` directory, systemd.v(7).

use std::cmp::Ordering;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::{FileStat, fstat};

use crate::architecture::{ARCHITECTURE_SECONDARY, Architecture, native_architecture};
use crate::chase::{ChaseFlags, chaseat};
use crate::fd_util::{AT_FDCWD, fd_reopen};
use crate::parse_util::safe_atou;
use crate::path_util::{
    empty_to_root, filename_is_valid, path_compare_filename, path_extract_directory,
    path_extract_filename, path_extract_filename_full, path_join, skip_leading_slash,
};
use crate::recurse_dir::{RecurseDirFlags, readdir_all};
use crate::stat_util::inode_type_to_string;
use crate::string_util::{VersionFlags, strverscmp_improved, version_is_valid};
use crate::{Errno, Result};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct PickFlags: u32 {
        /// Look for an architecture suffix.
        const ARCHITECTURE = 1 << 0;
        /// Look for counters of the tries left and done.
        const TRIES = 1 << 1;
        /// Return the resolved path, rather than the path of the entry.
        const RESOLVE = 1 << 2;
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PickFilter<'a> {
    /// `1 << DT_REG` and so on, 0 if anything will do.
    pub type_mask: u32,
    /// `basename` and `suffix` may be overridden by the path.
    pub basename: Option<&'a str>,
    pub version: Option<&'a str>,
    pub architecture: Option<Architecture>,
    pub suffix: Option<&'a str>,
}

pub const PICK_FILTER_IMAGE_RAW: PickFilter = PickFilter {
    type_mask: 1 << libc::DT_REG | 1 << libc::DT_BLK,
    basename: None,
    version: None,
    architecture: None,
    suffix: Some(".raw"),
};
pub const PICK_FILTER_IMAGE_DIR: PickFilter = PickFilter {
    type_mask: 1 << libc::DT_DIR,
    basename: None,
    version: None,
    architecture: None,
    suffix: None,
};
pub const PICK_FILTER_IMAGE_MSTACK: PickFilter = PickFilter {
    type_mask: 1 << libc::DT_DIR,
    basename: None,
    version: None,
    architecture: None,
    suffix: Some(".mstack"),
};
pub const PICK_FILTER_IMAGE_ANY: [PickFilter; 3] = [
    PICK_FILTER_IMAGE_RAW,
    PICK_FILTER_IMAGE_MSTACK,
    PICK_FILTER_IMAGE_DIR,
];

#[derive(Debug)]
pub struct PickResult {
    pub path: String,
    /// `O_PATH`
    pub fd: OwnedFd,
    pub st: FileStat,
    pub version: Option<String>,
    pub architecture: Option<Architecture>,
    /// `u32::MAX` if there is no counter.
    pub tries_left: u32,
    pub tries_done: u32,
}

/// The better pick is the greater one.
pub fn pick_result_compare(a: &PickResult, b: &PickResult, flags: PickFlags) -> Ordering {
    let when = |flag, d: Ordering| {
        if flags.contains(flag) {
            d
        } else {
            Ordering::Equal
        }
    };
    let version = |r: &PickResult| r.version.clone().unwrap_or_default();
    let is = |r: &PickResult, a: Architecture| r.architecture == Some(a);
    let native = native_architecture();

    when(
        PickFlags::TRIES,
        (a.tries_left != 0).cmp(&(b.tries_left != 0)),
    )
    .then_with(|| strverscmp_improved(&version(a), &version(b)))
    .then_with(|| when(PickFlags::ARCHITECTURE, is(a, native).cmp(&is(b, native))))
    .then_with(|| {
        let d = ARCHITECTURE_SECONDARY.map_or(Ordering::Equal, |s| is(a, s).cmp(&is(b, s)));
        when(PickFlags::ARCHITECTURE, d)
    })
    .then_with(|| when(PickFlags::TRIES, a.tries_left.cmp(&b.tries_left)))
    .then_with(|| when(PickFlags::TRIES, b.tries_done.cmp(&a.tries_done)))
    .then_with(|| path_compare_filename(&a.path, &b.path))
}

/// `<basename>_<version>_<architecture><suffix>`, where all but the suffix are optional. `None` if
/// the filter leaves something open, so that the directory has to be searched.
fn format_fname(filter: &PickFilter, flags: PickFlags) -> Result<Option<String>> {
    if flags.contains(PickFlags::TRIES) || filter.version.is_none() {
        return Ok(None);
    }
    let architecture = filter
        .architecture
        .filter(|_| flags.contains(PickFlags::ARCHITECTURE));
    let mut name = String::new();
    for part in [
        filter.basename,
        filter.version,
        architecture.map(Architecture::as_str),
    ]
    .into_iter()
    .flatten()
    {
        if !name.is_empty() {
            name.push('_');
        }
        name.push_str(part);
    }
    name.push_str(filter.suffix.unwrap_or_default());
    if !filename_is_valid(&name) {
        return Err(Errno::EINVAL);
    }
    Ok(Some(name))
}

fn mode_to_dt(mode: libc::mode_t) -> u32 {
    (mode & libc::S_IFMT) >> 12
}

/// What to complain about if a directory was found instead of what is in `type_mask`.
fn errno_from_directory(type_mask: u32) -> Errno {
    if type_mask == 1 << libc::DT_BLK {
        Errno::ENOTBLK
    } else if type_mask == 1 << libc::DT_SOCK {
        Errno::ENOTSOCK
    } else {
        Errno::EISDIR
    }
}

/// Where the search happens. As decoration, `path` is what log messages call `root_fd`.
#[derive(Clone, Copy)]
struct Root<'a> {
    path: Option<&'a str>,
    root_fd: BorrowedFd<'a>,
    dir_fd: BorrowedFd<'a>,
}

impl Root<'_> {
    fn chase(&self, path: &str) -> Result<(String, OwnedFd)> {
        let c = chaseat(self.root_fd, self.dir_fd, path, ChaseFlags::empty())?;
        Ok((c.path, c.fd.ok_or(Errno::ENOENT)?))
    }

    fn name(&self) -> &str {
        empty_to_root(self.path)
    }
}

fn pin_choice(
    root: Root,
    mut inode_path: String,
    inode_fd: Option<OwnedFd>,
    (tries_left, tries_done): (u32, u32),
    filter: &PickFilter,
    flags: PickFlags,
) -> Result<Option<PickResult>> {
    let resolve = flags.contains(PickFlags::RESOLVE);
    let fd = match inode_fd {
        Some(fd) if !resolve => fd,
        inode_fd => {
            let (resolved, fd) = root.chase(&inode_path)?;
            if resolve {
                inode_path = resolved;
            }
            inode_fd.unwrap_or(fd)
        }
    };

    let st = fstat(&fd).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to stat discovered inode '{}{}'",
            root.name(),
            skip_leading_slash(&inode_path)
        )
    })?;
    if filter.type_mask != 0 && filter.type_mask >> mode_to_dt(st.st_mode) & 1 == 0 {
        log_debug!(
            "Inode '{}/{}' has wrong type, found '{}'.",
            root.name(),
            skip_leading_slash(&inode_path),
            inode_type_to_string(st.st_mode).unwrap_or("(null)")
        );
        return Ok(None);
    }

    Ok(Some(PickResult {
        path: inode_path,
        fd,
        st,
        version: filter.version.map(Into::into),
        architecture: filter.architecture,
        tries_left,
        tries_done,
    }))
}

/// `+LEFT` or `+LEFT-DONE`
fn parse_tries(s: &str) -> Option<(u32, u32)> {
    let s = s.strip_prefix('+')?;
    let (left, done) = s.split_once('-').unwrap_or((s, "0"));
    let number = |s: &str| {
        let digits = !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if digits { safe_atou(s).ok() } else { None }
    };
    Some((number(left)?, number(done)?))
}

fn architecture_matches(filter: &PickFilter, a: Option<Architecture>) -> bool {
    match filter.architecture {
        Some(wanted) => a == Some(wanted),
        None => a.is_none() || a == Some(native_architecture()) || a == ARCHITECTURE_SECONDARY,
    }
}

const NO_TRIES: (u32, u32) = (u32::MAX, u32::MAX);

/// Keeps the better one of both.
fn keep_better(best: &mut Option<PickResult>, found: PickResult, flags: PickFlags) {
    if let Some(best) = best
        && pick_result_compare(&found, best, flags).is_le()
    {
        log_debug!(
            "Found entry '{}' but previously found entry '{}' matches better, hence skipping entry.",
            found.path,
            best.path
        );
        return;
    }
    *best = Some(found);
}

fn make_choice(
    root: Root,
    inode_path: &str,
    filter: &PickFilter,
    flags: PickFlags,
) -> Result<Option<PickResult>> {
    let (_, inode_fd) = root.chase(inode_path)?;

    let name = format_fname(filter, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to format file name"))?;
    if let Some(name) = name {
        let p = path_join(&[inode_path, &name]);
        let (object_path, object_fd) = match root.chase(&p) {
            Err(Errno::ENOENT) => return Ok(None),
            Err(e) => {
                let p = skip_leading_slash(&p);
                return Err(log_debug_errno!(e, "Failed to open '{}/{p}'", root.name()));
            }
            Ok(o) => o,
        };
        let path = if flags.contains(PickFlags::RESOLVE) {
            object_path
        } else {
            p
        };
        return pin_choice(
            root,
            path,
            Some(object_fd),
            NO_TRIES,
            filter,
            flags & !PickFlags::RESOLVE,
        );
    }

    let shown = || skip_leading_slash(inode_path);
    let flags_dir = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let enumerate_fd = fd_reopen(inode_fd.as_fd(), flags_dir).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to reopen '{}/{}' as directory",
            root.name(),
            shown()
        )
    })?;
    let entries = readdir_all(enumerate_fd.as_fd(), RecurseDirFlags::empty()).map_err(|e| {
        log_debug_errno!(e, "Failed to read directory '{}/{}'", root.name(), shown())
    })?;

    let mut best = None;
    for entry in &entries {
        let Ok(name) = entry.name.to_str() else {
            continue;
        };
        let mut e = name;
        if let Some(basename) = filter.basename.filter(|b| !b.is_empty()) {
            let Some(rest) = e.strip_prefix(basename).and_then(|e| e.strip_prefix('_')) else {
                continue;
            };
            e = rest;
        }
        if let Some(suffix) = filter.suffix.filter(|s| !s.is_empty()) {
            let Some(rest) = e.strip_suffix(suffix) else {
                continue;
            };
            e = rest;
        }

        let mut tries = NO_TRIES;
        if flags.contains(PickFlags::TRIES)
            && let Some(plus) = e.rfind('+')
            && let Some(t) = parse_tries(&e[plus..])
        {
            tries = t;
            e = &e[..plus];
        }

        let mut a = None;
        if flags.contains(PickFlags::ARCHITECTURE) {
            let underscore = e.rfind('_');
            a = underscore.and_then(|u| Architecture::from_string(&e[u + 1..]));
            if !architecture_matches(filter, a) {
                log_debug!(
                    "Found entry with architecture '{}' which is not what we are looking for, ignoring entry.",
                    a.map_or("any", Architecture::as_str)
                );
                continue;
            }
            e = &e[..underscore.unwrap_or(e.len())];
        }

        if !version_is_valid(e, VersionFlags::empty()) {
            log_debug!("Version string '{e}' of entry '{name}' is invalid, ignoring entry.");
            continue;
        }
        if let Some(version) = filter.version
            && version != e
        {
            log_debug!(
                "Found entry with version string '{e}', but was looking for '{version}', ignoring entry."
            );
            continue;
        }

        let filter = PickFilter {
            version: Some(e).filter(|e| !e.is_empty()),
            architecture: a,
            ..*filter
        };
        let p = path_join(&[inode_path, name]);
        if let Some(found) = pin_choice(root, p, None, tries, &filter, flags)? {
            keep_better(&mut best, found, flags);
        }
    }
    Ok(best)
}

/// `None` where a path has no such part, as it is the root directory, or a mere file name.
fn optional<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Err(Errno::EADDRNOTAVAIL | Errno::EDESTADDRREQ) => Ok(None),
        r => r.map(Some),
    }
}

/// `path` can be a directory `NAME.SUFFIX.v`, whose name makes the pattern, or `DIR.v/NAME___.SUFFIX`,
/// where the last component is the pattern. With a basename in the filter it is any directory.
/// Everything else is taken as it is.
fn path_pick_one(
    root: Root,
    path: &str,
    filter: &PickFilter,
    flags: PickFlags,
) -> Result<Option<PickResult>> {
    if filter.basename.is_some() {
        return make_choice(root, path, filter, flags);
    }
    let bypass = || pin_choice(root, path.into(), None, NO_TRIES, filter, flags);

    let (fname, is_directory) = match path_extract_filename_full(path) {
        Err(Errno::EADDRNOTAVAIL) => return bypass(),
        r => r?,
    };
    if let Some(stem) = fname.strip_suffix(".v") {
        let basename = filter
            .suffix
            .and_then(|s| stem.strip_suffix(s))
            .unwrap_or(stem);
        return make_choice(
            root,
            path,
            &PickFilter {
                basename: Some(basename),
                ..*filter
            },
            flags,
        );
    }

    let Some((basename, suffix)) = fname.rsplit_once("___") else {
        return bypass();
    };
    let Some(dir) = optional(path_extract_directory(path))? else {
        return bypass();
    };
    let parent = match path_extract_filename(&dir) {
        Err(Errno::EADDRNOTAVAIL) => return bypass(),
        r => r?,
    };
    if !parent.ends_with(".v") {
        return bypass();
    }

    let mut type_mask = filter.type_mask;
    if is_directory {
        if type_mask != 0 && type_mask >> libc::DT_DIR & 1 == 0 {
            log_debug!("Specified pattern ends in '/', but not looking for directories, refusing.");
            return Err(errno_from_directory(type_mask));
        }
        type_mask = 1 << libc::DT_DIR;
    }
    let suffix = Some(suffix).filter(|s| !s.is_empty());
    make_choice(
        root,
        &dir,
        &PickFilter {
            type_mask,
            basename: Some(basename),
            suffix,
            ..*filter
        },
        flags,
    )
}

/// The best entry any of the filters finds. `None` if there is a directory to pick from, but nothing
/// in it matches.
pub fn path_pick(
    root_path: Option<&str>,
    root_fd: BorrowedFd,
    dir_fd: BorrowedFd,
    path: &str,
    filters: &[PickFilter],
    flags: PickFlags,
) -> Result<Option<PickResult>> {
    let root = Root {
        path: root_path,
        root_fd,
        dir_fd,
    };
    let mut best = None;
    for filter in filters {
        if let Some(result) = path_pick_one(root, path, filter, flags)? {
            keep_better(&mut best, result, flags);
        }
    }
    Ok(best)
}

/// Replaces the path by the entry. `None` if it does not exist, and was left as it is.
pub fn path_pick_update_warn(
    path: &mut String,
    filters: &[PickFilter],
    flags: PickFlags,
) -> Result<Option<PickResult>> {
    let result = match path_pick(None, AT_FDCWD, AT_FDCWD, path, filters, flags) {
        Err(Errno::ENOENT) => {
            log_debug!("Path '{path}' doesn't exist, leaving as is.");
            return Ok(None);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to pick version on path '{path}'"
            ));
        }
        Ok(None) => {
            log_error!("No matching entries in versioned directory '{path}' found.");
            return Err(Errno::ENOENT);
        }
        Ok(Some(result)) => result,
    };
    log_debug!(
        "Resolved versioned directory pattern '{}' to file '{path}' as version '{}'.",
        result.path,
        result.version.as_deref().unwrap_or("n/a")
    );
    path.clone_from(&result.path);
    Ok(Some(result))
}

/// Whether [`path_pick`] would search a directory for this path.
pub fn path_uses_vpick(path: &str) -> Result<bool> {
    let Some(fname) = optional(path_extract_filename(path))? else {
        return Ok(false);
    };
    if fname.ends_with(".v") {
        return Ok(true);
    }
    if !fname.contains("___") {
        return Ok(false);
    }
    let Some(dir) = optional(path_extract_directory(path))? else {
        return Ok(false);
    };
    Ok(optional(path_extract_filename(&dir))?.is_some_and(|parent| parent.ends_with(".v")))
}

#[cfg(test)]
#[path = "tests/vpick.rs"]
mod tests;
