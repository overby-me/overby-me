//! Like ftw(), but built around `openat()`, `statx()` and `O_PATH`.

use crate::dirent_util::{Dirent, mode_to_dirent_type, read_entries_no_type, statx_cstr};
use crate::fd_util::fd_reopen;
use crate::fs_util::xopenat;
use crate::mountpoint_util::is_mount_point_at;
use crate::stat_util::STATX_ATTR_MOUNT_ROOT;
use crate::{Errno, Result};
use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use nix::unistd::{UnlinkatFlags, unlinkat};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

const DEFAULT_RECURSION_MAX: u32 = 100;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct RecurseDirFlags: u32 {
        const SORT = 1 << 0;
        /// All of them. `.` and `..` are never returned.
        const IGNORE_DOT = 1 << 1;
        const ENSURE_TYPE = 1 << 2;
        const MUST_BE_DIRECTORY = 1 << 3;
        const MUST_BE_REGULAR = 1 << 4;
        const MUST_BE_SYMLINK = 1 << 5;
        const MUST_BE_SOCKET = 1 << 6;
        const MUST_BE_MASK = 0xf << 3;
        /// Skip submounts.
        const SAME_MOUNT = 1 << 7;
        /// Pass an open descriptor for every entry: `O_DIRECTORY` for directories, else `O_PATH`.
        const INODE_FD = 1 << 8;
        /// `Enter` and `Leave` for the directory we start with as well, without a dirent.
        const TOPLEVEL = 1 << 9;
    }
}

fn ignore_dirent(de: &Dirent, flags: RecurseDirFlags) -> bool {
    if flags.intersects(RecurseDirFlags::MUST_BE_MASK) {
        let f = match de.kind {
            libc::DT_DIR => RecurseDirFlags::MUST_BE_DIRECTORY,
            libc::DT_REG => RecurseDirFlags::MUST_BE_REGULAR,
            libc::DT_LNK => RecurseDirFlags::MUST_BE_SYMLINK,
            libc::DT_SOCK => RecurseDirFlags::MUST_BE_SOCKET,
            _ => return true,
        };
        if !flags.contains(f) {
            return true;
        }
    }
    flags.contains(RecurseDirFlags::IGNORE_DOT) && de.name.to_bytes().starts_with(b".")
}

/// The whole directory, except for `.` and `..`.
pub fn readdir_all(dir_fd: BorrowedFd, flags: RecurseDirFlags) -> Result<Vec<Dirent>> {
    // Not a duplicate, which would share its offset with the descriptor of the caller.
    let mut dir = Dir::from_fd(fd_reopen(dir_fd, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)?)?;
    let mut l = read_entries_no_type(&mut dir)?;
    if flags.intersects(RecurseDirFlags::ENSURE_TYPE | RecurseDirFlags::MUST_BE_MASK) {
        let mut known = Vec::with_capacity(l.len());
        for mut de in l {
            match de.ensure_type(dir_fd) {
                Ok(()) => known.push(de),
                Err(Errno::ENOENT) => {}
                Err(e) => return Err(e),
            }
        }
        l = known;
    }
    l.retain(|de| !ignore_dirent(de, flags));
    if flags.contains(RecurseDirFlags::SORT) {
        l.sort_by(|a, b| a.name.cmp(&b.name));
    }
    Ok(l)
}

pub fn readdir_all_at(fd: BorrowedFd, path: &str, flags: RecurseDirFlags) -> Result<Vec<Dirent>> {
    readdir_all(
        xopenat(fd, path, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)?.as_fd(),
        flags,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecurseDirEvent {
    /// Before looking into a directory.
    Enter,
    Leave,
    /// Anything that is not a directory.
    Entry,
    /// A submount we do not look into.
    SkipMount,
    /// A directory that is too deep.
    SkipDepth,
    // For these there is neither statx data nor an inode descriptor.
    OpenDirError(Errno),
    OpenInodeError(Errno),
    StatInodeError(Errno),
}

/// What the callback wants to happen next. Errors terminate the whole recursion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecurseDirResult {
    Continue,
    /// Do not process further siblings.
    LeaveDirectory,
    /// Only makes a difference for `Enter`.
    SkipEntry,
    /// Remove the entry and continue.
    Unlink,
    /// The same, but ignore failure.
    UnlinkGraceful,
    /// Terminate the recursion successfully.
    Stop,
}

pub struct RecurseDirItem<'a> {
    /// What was passed in, with the entry appended. Lossy if a name is not UTF-8.
    pub path: Option<&'a str>,
    /// The same as it is.
    pub path_bytes: Option<&'a [u8]>,
    /// The directory the entry is in, `None` for the top level.
    pub dir_fd: Option<BorrowedFd<'a>>,
    /// A directory opened for reading, or with `INODE_FD` anything else opened with `O_PATH`.
    pub inode_fd: Option<BorrowedFd<'a>>,
    /// `None` for the top level.
    pub de: Option<&'a Dirent>,
    /// `None` if `statx_mask` is 0.
    pub sx: Option<&'a libc::statx>,
}

pub type RecurseDirFunc<'a> =
    dyn FnMut(RecurseDirEvent, &RecurseDirItem) -> Result<RecurseDirResult> + 'a;

/// `n_depth_max` is limited to 100 by default. Returns true if the callback asked to stop.
pub fn recurse_dir(
    dir_fd: BorrowedFd,
    path: Option<&str>,
    statx_mask: u32,
    n_depth_max: Option<u32>,
    flags: RecurseDirFlags,
    func: &mut RecurseDirFunc,
) -> Result<bool> {
    let path = path.map(str::as_bytes);
    recurse_dir_bytes(dir_fd, path, statx_mask, n_depth_max, flags, func)
}

/// `path_join()`
fn path_append(path: &[u8], name: &[u8]) -> Vec<u8> {
    let slash: &[u8] = if path.is_empty() || path.ends_with(b"/") {
        b""
    } else {
        b"/"
    };
    [path, slash, name].concat()
}

#[expect(
    clippy::too_many_lines,
    reason = "one loop with the steps of upstream's function, which share the descriptors and the statx data"
)]
fn recurse_dir_bytes(
    dir_fd: BorrowedFd,
    path: Option<&[u8]>,
    statx_mask: u32,
    n_depth_max: Option<u32>,
    flags: RecurseDirFlags,
    func: &mut RecurseDirFunc,
) -> Result<bool> {
    use RecurseDirEvent as E;
    use RecurseDirResult as R;

    let n_depth_max = n_depth_max.unwrap_or(DEFAULT_RECURSION_MAX);
    if n_depth_max == 0 {
        return Err(Errno::EOVERFLOW);
    }

    let text = path.map(String::from_utf8_lossy);
    let mut root_sx = None;
    if flags.contains(RecurseDirFlags::TOPLEVEL) {
        if statx_mask != 0 {
            root_sx = Some(statx_cstr(dir_fd, c"", libc::AT_EMPTY_PATH, statx_mask)?);
        }
        let item = RecurseDirItem {
            path: text.as_deref(),
            path_bytes: path,
            dir_fd: None,
            inode_fd: Some(dir_fd),
            de: None,
            sx: root_sx.as_ref(),
        };
        match func(E::Enter, &item)? {
            R::Continue => {}
            R::LeaveDirectory | R::SkipEntry => return Ok(false),
            _ => return Ok(true),
        }
    }

    for mut de in readdir_all(dir_fd, flags & !RecurseDirFlags::ENSURE_TYPE)? {
        let name = de.name.to_bytes();
        let path_bytes = path.map_or_else(|| name.to_vec(), |path| path_append(path, name));
        let p = String::from_utf8_lossy(&path_bytes);

        // Tells the callback about something it cannot do more about than to give up. Returns
        // whether to go on with the next entry.
        let mut skip =
            |event, inode_fd: Option<&OwnedFd>, de: &Dirent, sx: Option<&libc::statx>| {
                let inode_fd = inode_fd.map(AsFd::as_fd);
                func(
                    event,
                    &RecurseDirItem {
                        path: Some(&p),
                        path_bytes: Some(&path_bytes),
                        dir_fd: Some(dir_fd),
                        inode_fd,
                        de: Some(de),
                        sx,
                    },
                )
            };
        macro_rules! skip {
            ($($args:expr),*) => {
                match skip($($args),*)? {
                    R::Continue | R::SkipEntry => continue,
                    R::LeaveDirectory => break,
                    _ => return Ok(true),
                }
            };
        }

        let open = |flags| {
            let flags = flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
            nix::fcntl::openat(dir_fd, de.name.as_c_str(), flags, Mode::empty())
        };
        let mut sx = None;
        let mut subdir_fd = None;
        let mut inode_fd = None;

        if matches!(de.kind, libc::DT_UNKNOWN | libc::DT_DIR) {
            match open(OFlag::O_DIRECTORY) {
                Ok(fd) => {
                    if statx_mask != 0 || flags.contains(RecurseDirFlags::SAME_MOUNT) {
                        sx = Some(statx_cstr(
                            fd.as_fd(),
                            c"",
                            libc::AT_EMPTY_PATH,
                            statx_mask,
                        )?);
                    }
                    subdir_fd = Some(fd);
                    de.kind = libc::DT_DIR;
                }
                Err(Errno::ENOENT) => continue,
                // Not a directory after all.
                Err(Errno::ENOTDIR | Errno::ELOOP) => {}
                Err(e) => {
                    log_debug_errno!(e, "Failed to open directory '{p}'");
                    skip!(E::OpenDirError(e), None, &de, None);
                }
            }
        }

        if subdir_fd.is_none() {
            if flags.contains(RecurseDirFlags::INODE_FD) {
                let fd = match open(OFlag::O_PATH) {
                    Ok(fd) => fd,
                    Err(Errno::ENOENT) => continue,
                    Err(e) => {
                        log_debug_errno!(e, "Failed to open directory entry '{p}'");
                        skip!(E::OpenInodeError(e), None, &de, None);
                    }
                };
                let x = statx_cstr(
                    fd.as_fd(),
                    c"",
                    libc::AT_EMPTY_PATH,
                    statx_mask | libc::STATX_TYPE,
                )?;
                if u32::from(x.stx_mode) & libc::S_IFMT == libc::S_IFDIR {
                    // Somebody replaced it quickly. Now that the inode is pinned that is no problem.
                    subdir_fd = Some(fd_reopen(
                        fd.as_fd(),
                        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                    )?);
                } else {
                    inode_fd = Some(fd);
                }
                sx = Some(x);
            } else if statx_mask != 0
                || (de.kind == libc::DT_UNKNOWN && flags.contains(RecurseDirFlags::ENSURE_TYPE))
            {
                match statx_cstr(
                    dir_fd,
                    &de.name,
                    libc::AT_SYMLINK_NOFOLLOW,
                    statx_mask | libc::STATX_TYPE,
                ) {
                    Ok(x) if u32::from(x.stx_mode) & libc::S_IFMT == libc::S_IFDIR => {
                        // We could try to open it once more, but against somebody who races with us
                        // there is little to win.
                        log_debug!("Non-directory entry '{p}' suddenly became a directory.");
                        skip!(E::StatInodeError(Errno::EISDIR), None, &de, None);
                    }
                    Ok(x) => sx = Some(x),
                    Err(Errno::ENOENT) => continue,
                    Err(e) => {
                        log_debug_errno!(e, "Failed to stat directory entry '{p}'");
                        skip!(E::StatInodeError(e), None, &de, None);
                    }
                }
            }
        }

        if let Some(sx) = &sx {
            if sx.stx_mask & libc::STATX_TYPE != 0 {
                de.kind = mode_to_dirent_type(sx.stx_mode.into());
            }
            if sx.stx_mask & libc::STATX_INO != 0 {
                de.ino = sx.stx_ino;
            }
        }
        let user_sx = sx.as_ref().filter(|_| statx_mask != 0);

        let r = if let Some(subdir_fd) = &subdir_fd {
            if flags.contains(RecurseDirFlags::SAME_MOUNT) {
                let is_mount = match &sx {
                    Some(sx) if sx.stx_attributes_mask & STATX_ATTR_MOUNT_ROOT != 0 => {
                        sx.stx_attributes & STATX_ATTR_MOUNT_ROOT != 0
                    }
                    _ => is_mount_point_at(subdir_fd.as_fd(), "", 0).unwrap_or_else(|e| {
                        log_debug_errno!(
                            e,
                            "Failed to determine whether {p} is a submount, assuming not"
                        );
                        false
                    }),
                };
                if is_mount {
                    skip!(E::SkipMount, Some(subdir_fd), &de, user_sx);
                }
            }
            if n_depth_max <= 1 {
                skip!(E::SkipDepth, Some(subdir_fd), &de, user_sx);
            }

            match skip(E::Enter, Some(subdir_fd), &de, user_sx)? {
                R::Continue => {
                    let flags = flags & !RecurseDirFlags::TOPLEVEL;
                    if recurse_dir_bytes(
                        subdir_fd.as_fd(),
                        Some(&path_bytes),
                        statx_mask,
                        Some(n_depth_max - 1),
                        flags,
                        func,
                    )? {
                        return Ok(true);
                    }
                    let item = RecurseDirItem {
                        path: Some(&p),
                        path_bytes: Some(&path_bytes),
                        dir_fd: Some(dir_fd),
                        inode_fd: Some(subdir_fd.as_fd()),
                        de: Some(&de),
                        sx: user_sx,
                    };
                    func(E::Leave, &item)?
                }
                r => r,
            }
        } else {
            skip(E::Entry, inode_fd.as_ref(), &de, user_sx)?
        };

        match r {
            R::Continue | R::SkipEntry => {}
            R::LeaveDirectory => break,
            R::Stop => return Ok(true),
            R::Unlink | R::UnlinkGraceful => {
                let f = if subdir_fd.is_some() {
                    UnlinkatFlags::RemoveDir
                } else {
                    UnlinkatFlags::NoRemoveDir
                };
                drop((subdir_fd, inode_fd));
                if let Err(e) = unlinkat(dir_fd, de.name.as_c_str(), f) {
                    if r != R::UnlinkGraceful {
                        return Err(e);
                    }
                    log_debug_errno!(e, "Unable to remove '{p}', ignoring");
                }
            }
        }
    }

    if flags.contains(RecurseDirFlags::TOPLEVEL) {
        let item = RecurseDirItem {
            path: text.as_deref(),
            path_bytes: path,
            dir_fd: None,
            inode_fd: Some(dir_fd),
            de: None,
            sx: root_sx.as_ref(),
        };
        return Ok(!matches!(
            func(E::Leave, &item)?,
            R::LeaveDirectory | R::SkipEntry | R::Continue
        ));
    }
    Ok(false)
}

pub fn recurse_dir_at(
    atfd: BorrowedFd,
    path: Option<&str>,
    statx_mask: u32,
    n_depth_max: Option<u32>,
    flags: RecurseDirFlags,
    func: &mut RecurseDirFunc,
) -> Result<bool> {
    let fd = nix::fcntl::openat(
        atfd,
        path.unwrap_or("."),
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    recurse_dir(fd.as_fd(), path, statx_mask, n_depth_max, flags, func)
}

#[cfg(test)]
#[path = "tests/recurse_dir.rs"]
mod tests;
