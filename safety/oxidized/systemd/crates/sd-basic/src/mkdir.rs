use crate::btrfs_util::BtrfsSubvolFlags;
use crate::chase::{ChaseFlags, chase_and_open, chaseat};
use crate::fd_util::{AT_FDCWD, XAT_FDROOT};
use crate::fs_util::{XOpenFlags, chmod_and_chown_at, xopenat_full};
use crate::label_util::LabelFixFlags;
use crate::log::{LOG_DEBUG, LOG_WARNING};
use crate::path_util::{
    PathStartsWithFlags, path_extract_directory, path_extract_filename, path_find_first_component,
    path_find_last_component, path_is_safe, path_startswith_full,
};
use crate::selinux_util::{
    LabelContext, mac_selinux_create_file_clear, mac_selinux_create_file_prepare_at,
};
use crate::smack_util::mac_smack_fix_full;
use crate::stat_util::{is_dir, is_dir_at, xfstatat};
use crate::time::{USEC_INFINITY, Usec, timespec_store};
use crate::{Errno, Result};
use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, mkdirat};
use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

const UID_INVALID: libc::uid_t = libc::uid_t::MAX;
const GID_INVALID: libc::gid_t = libc::gid_t::MAX;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct MkdirFlags: u32 {
        const FOLLOW_SYMLINK = 1 << 0;
        /// Whatever it is, even a file.
        const IGNORE_EXISTING = 1 << 1;
        /// Warn if the directory exists with another mode or owner.
        const WARN_MODE = 1 << 2;
    }
}

/// How to create a directory.
#[derive(Clone, Copy)]
pub enum MkdiratFunc<'a> {
    Plain,
    /// [`mkdirat_label`]
    Label(Option<&'a LabelContext>),
}

impl MkdiratFunc<'_> {
    fn call(self, dir_fd: BorrowedFd, path: &str, mode: libc::mode_t) -> Result {
        match self {
            Self::Plain => mkdirat(dir_fd, path, Mode::from_bits_truncate(mode)),
            Self::Label(context) => mkdirat_label(dir_fd, path, mode, context),
        }
    }
}

/// Fails with `EEXIST` or `ENOTDIR` if there is something that does not match, unless it is to be
/// ignored.
pub fn mkdirat_safe_internal(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    flags: MkdirFlags,
    mkdirat: MkdiratFunc,
) -> Result {
    match mkdirat.call(dir_fd, path, mode) {
        Err(Errno::EEXIST) => {}
        Err(e) => return Err(e),
        Ok(()) => return chmod_and_chown_at(dir_fd, path, mode, uid, gid).map(drop),
    }

    let mut st = xfstatat(dir_fd, path, false)?;
    if flags.contains(MkdirFlags::FOLLOW_SYMLINK) && st.st_mode & libc::S_IFMT == libc::S_IFLNK {
        let c = chaseat(XAT_FDROOT, dir_fd, path, ChaseFlags::NONEXISTENT)?;
        if !c.exists {
            let flags = flags & !MkdirFlags::FOLLOW_SYMLINK;
            return mkdirat_safe_internal(dir_fd, &c.path, mode, uid, gid, flags, mkdirat);
        }
        st = xfstatat(dir_fd, &c.path, false)?;
    }
    if flags.contains(MkdirFlags::IGNORE_EXISTING) {
        return Ok(());
    }

    let level = if flags.contains(MkdirFlags::WARN_MODE) {
        LOG_WARNING
    } else {
        LOG_DEBUG
    };
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        log_full!(
            level,
            "Path \"{path}\" already exists and is not a directory, refusing."
        );
        return Err(Errno::ENOTDIR);
    }
    if st.st_mode & !mode & 0o777 != 0 {
        log_full!(
            level,
            "Directory \"{path}\" already exists, but has mode {:04o} that is too permissive ({mode:04o} was requested), refusing.",
            st.st_mode & 0o777
        );
        return Err(Errno::EEXIST);
    }
    if (uid != UID_INVALID && st.st_uid != uid) || (gid != GID_INVALID && st.st_gid != gid) {
        let format = |id: u32| {
            if id == u32::MAX {
                "-".into()
            } else {
                id.to_string()
            }
        };
        log_full!(
            level,
            "Directory \"{path}\" already exists, but is owned by {}:{} ({}:{} was requested), refusing.",
            st.st_uid,
            st.st_gid,
            format(uid),
            format(gid)
        );
        return Err(Errno::EEXIST);
    }
    Ok(())
}

pub fn mkdirat_safe(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    flags: MkdirFlags,
) -> Result {
    mkdirat_safe_internal(dir_fd, path, mode, uid, gid, flags, MkdiratFunc::Plain)
}

pub fn mkdir_safe(
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    flags: MkdirFlags,
) -> Result {
    mkdirat_safe(AT_FDCWD, path, mode, uid, gid, flags)
}

pub fn mkdirat_parents_internal(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    flags: MkdirFlags,
    mkdirat: MkdiratFunc,
) -> Result {
    if path.is_empty() {
        return Ok(());
    }
    if !path_is_safe(path) {
        return Err(Errno::ENOTDIR);
    }
    let Some(last) = path_find_last_component(path, false, &mut None)? else {
        return Ok(());
    };
    let parent = &path[..path.len() - last.rest.len()];
    if parent.is_empty() {
        return Ok(());
    }
    match is_dir_at(dir_fd, parent, true) {
        Ok(true) => return Ok(()),
        Ok(false) => return Err(Errno::ENOTDIR),
        Err(_) => {}
    }

    let mut p = parent;
    while let Some(c) = path_find_first_component(&mut p, false)? {
        let prefix = &parent[..parent.len() - c.rest.len() + c.name.len()];
        let flags = flags | MkdirFlags::IGNORE_EXISTING;
        match mkdirat_safe_internal(dir_fd, prefix, mode, uid, gid, flags, mkdirat) {
            Err(e) if e != Errno::EEXIST => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// With a prefix, only creates what is below it. `EINVAL` if the path is not.
pub fn mkdir_parents_internal(
    prefix: Option<&str>,
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    flags: MkdirFlags,
    mkdirat: MkdiratFunc,
) -> Result {
    let Some(prefix) = prefix else {
        return mkdirat_parents_internal(AT_FDCWD, path, mode, uid, gid, flags, mkdirat);
    };
    let p = path_startswith_full(path, prefix, PathStartsWithFlags::REFUSE_DOT_DOT)
        .ok_or(Errno::EINVAL)?;
    let fd = open(
        prefix,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    mkdirat_parents_internal(fd.as_fd(), p, mode, uid, gid, flags, mkdirat)
}

/// Creates the directories the path is in, but not its last component.
pub fn mkdirat_parents(dir_fd: BorrowedFd, path: &str, mode: libc::mode_t) -> Result {
    mkdirat_parents_internal(
        dir_fd,
        path,
        mode,
        UID_INVALID,
        GID_INVALID,
        MkdirFlags::empty(),
        MkdiratFunc::Plain,
    )
}

pub fn mkdir_parents(path: &str, mode: libc::mode_t) -> Result {
    mkdirat_parents(AT_FDCWD, path, mode)
}

pub fn mkdir_parents_safe(
    prefix: Option<&str>,
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    flags: MkdirFlags,
) -> Result {
    mkdir_parents_internal(prefix, path, mode, uid, gid, flags, MkdiratFunc::Plain)
}

pub fn mkdir_p_internal(
    prefix: Option<&str>,
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    flags: MkdirFlags,
    mkdirat: MkdiratFunc,
) -> Result {
    mkdir_parents_internal(
        prefix,
        path,
        mode,
        uid,
        gid,
        flags | MkdirFlags::FOLLOW_SYMLINK,
        mkdirat,
    )?;
    if uid == UID_INVALID && gid == GID_INVALID && flags.is_empty() {
        return match mkdirat.call(AT_FDCWD, path, mode) {
            Err(Errno::EEXIST) if is_dir(path, true) == Ok(true) => Ok(()),
            r => r,
        };
    }
    match mkdirat_safe_internal(AT_FDCWD, path, mode, uid, gid, flags, mkdirat) {
        Err(Errno::EEXIST) => Ok(()),
        r => r,
    }
}

/// `mkdir -p`
pub fn mkdir_p(path: &str, mode: libc::mode_t) -> Result {
    mkdir_p_internal(
        None,
        path,
        mode,
        UID_INVALID,
        GID_INVALID,
        MkdirFlags::empty(),
        MkdiratFunc::Plain,
    )
}

pub fn mkdir_p_safe(
    prefix: Option<&str>,
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    flags: MkdirFlags,
) -> Result {
    mkdir_p_internal(prefix, path, mode, uid, gid, flags, MkdiratFunc::Plain)
}

/// The context is for directories below another root directory, see [`crate::label_util::mac_label_context_new`].
pub fn mkdirat_label(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    label_context: Option<&LabelContext>,
) -> Result {
    mac_selinux_create_file_prepare_at(dir_fd, path, libc::S_IFDIR, label_context)?;
    let r = mkdirat(dir_fd, path, Mode::from_bits_truncate(mode));
    mac_selinux_create_file_clear();
    r?;
    mac_smack_fix_full(dir_fd, Some(path), None, LabelFixFlags::empty())
}

pub fn mkdir_label(path: &str, mode: libc::mode_t) -> Result {
    mkdirat_label(AT_FDCWD, path, mode, None)
}

pub fn mkdirat_safe_label(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    flags: MkdirFlags,
) -> Result {
    mkdirat_safe_internal(
        dir_fd,
        path,
        mode,
        uid,
        gid,
        flags,
        MkdiratFunc::Label(None),
    )
}

pub fn mkdir_safe_label(
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    flags: MkdirFlags,
) -> Result {
    mkdirat_safe_label(AT_FDCWD, path, mode, uid, gid, flags)
}

pub fn mkdirat_parents_label(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    label_context: Option<&LabelContext>,
) -> Result {
    mkdirat_parents_internal(
        dir_fd,
        path,
        mode,
        UID_INVALID,
        GID_INVALID,
        MkdirFlags::empty(),
        MkdiratFunc::Label(label_context),
    )
}

pub fn mkdir_parents_label(path: &str, mode: libc::mode_t) -> Result {
    mkdirat_parents_label(AT_FDCWD, path, mode, None)
}

pub fn mkdir_parents_safe_label(
    prefix: Option<&str>,
    path: &str,
    mode: libc::mode_t,
    uid: libc::uid_t,
    gid: libc::gid_t,
    flags: MkdirFlags,
) -> Result {
    mkdir_parents_internal(
        prefix,
        path,
        mode,
        uid,
        gid,
        flags,
        MkdiratFunc::Label(None),
    )
}

pub fn mkdir_p_label(path: &str, mode: libc::mode_t) -> Result {
    mkdir_p_internal(
        None,
        path,
        mode,
        UID_INVALID,
        GID_INVALID,
        MkdirFlags::empty(),
        MkdiratFunc::Label(None),
    )
}

fn futimens(fd: BorrowedFd, ts: [libc::timespec; 2]) -> Result {
    // SAFETY: the timestamps outlive the call.
    Errno::result(unsafe { libc::futimens(fd.as_raw_fd(), ts.as_ptr()) }).map(drop)
}

/// `mkdir -p` below a root directory. What is listed in `subvolumes` becomes a subvolume. Returns
/// whether the directory was created.
#[expect(
    clippy::implicit_hasher,
    reason = "callers that pass None would have to name a hasher"
)]
pub fn mkdir_p_root_full(
    root: Option<&str>,
    p: &str,
    uid: libc::uid_t,
    gid: libc::gid_t,
    m: libc::mode_t,
    ts: Usec,
    subvolumes: Option<&HashMap<String, BtrfsSubvolFlags>>,
) -> Result<bool> {
    let dfd = match path_extract_directory(p) {
        Err(Errno::EDESTADDRREQ) => open(
            ".",
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY,
            Mode::empty(),
        )?,
        Err(Errno::EADDRNOTAVAIL) => return Ok(false),
        Err(e) => return Err(e),
        Ok(pp) => {
            mkdir_p_root_full(root, &pp, uid, gid, m, ts, subvolumes)?;
            chase_and_open(
                &pp,
                root,
                ChaseFlags::PREFIX_ROOT,
                OFlag::O_CLOEXEC | OFlag::O_DIRECTORY,
            )?
        }
    };
    let bn = match path_extract_filename(p) {
        Err(Errno::EADDRNOTAVAIL) => return Ok(false),
        r => r?,
    };

    let mut flags = XOpenFlags::empty();
    if let Some(subvolume) = subvolumes.and_then(|s| s.get(p)) {
        flags |= XOpenFlags::SUBVOLUME;
        flags.set(
            XOpenFlags::NOCOW,
            subvolume.contains(BtrfsSubvolFlags::NODATACOW),
        );
    }
    let oflags =
        OFlag::O_DIRECTORY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let nfd = match xopenat_full(dfd.as_fd(), &bn, oflags, flags, m) {
        Err(Errno::EEXIST) => return Ok(false),
        r => r?,
    };
    if uid != UID_INVALID || gid != GID_INVALID {
        // SAFETY: takes no pointers.
        Errno::result(unsafe { libc::fchown(nfd.as_raw_fd(), uid, gid) })?;
    }
    if ts != USEC_INFINITY {
        let tspec = timespec_store(ts);
        let omit = libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        };
        futimens(dfd.as_fd(), [omit, tspec])?;
        futimens(nfd.as_fd(), [tspec, tspec])?;
    }
    Ok(true)
}

pub fn mkdir_p_root(
    root: Option<&str>,
    p: &str,
    uid: libc::uid_t,
    gid: libc::gid_t,
    m: libc::mode_t,
) -> Result<bool> {
    mkdir_p_root_full(root, p, uid, gid, m, USEC_INFINITY, None)
}

#[cfg(test)]
#[path = "tests/mkdir.rs"]
mod tests;
