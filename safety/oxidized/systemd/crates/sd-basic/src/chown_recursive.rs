//! `src/shared/chown-recursive.c`

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::dir::Dir;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{FileStat, Mode, fstat};

use crate::Result;
use crate::dirent_util::read_entries_no_type;
use crate::errno::errno_is_xattr_absent;
use crate::fd_util::{fd_dup, fd_reopen};
use crate::fs_util::fchmod_and_chown;
use crate::stat_util::stat_verify_directory;
use crate::user_util::{gid_is_valid, uid_is_valid};
use crate::xattr_util::xremovexattr;

fn chown_one(
    fd: BorrowedFd,
    st: &FileStat,
    uid: libc::uid_t,
    gid: libc::gid_t,
    mask: libc::mode_t,
) -> Result {
    for n in ["system.posix_acl_access", "system.posix_acl_default"] {
        match xremovexattr(fd, "", libc::AT_EMPTY_PATH, n) {
            Err(e) if !errno_is_xattr_absent(e) => return Err(e),
            _ => {}
        }
    }
    fchmod_and_chown(fd, st.st_mode & mask, uid, gid).map(drop)
}

fn chown_recursive_internal(
    fd: OwnedFd,
    st: &FileStat,
    uid: libc::uid_t,
    gid: libc::gid_t,
    mask: libc::mode_t,
) -> Result {
    let mut d = Dir::from_fd(fd)?;
    for de in read_entries_no_type(&mut d)? {
        if de.is_dot_or_dot_dot() {
            continue;
        }
        // Pinned, so that it cannot be replaced while we work on it.
        let path_fd = openat(
            &d,
            de.name.as_c_str(),
            OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
            Mode::empty(),
        )?;
        let fst = fstat(&path_fd)?;
        if fst.st_mode & libc::S_IFMT == libc::S_IFDIR {
            let subdir_fd = fd_reopen(
                path_fd.as_fd(),
                OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOATIME,
            )?;
            chown_recursive_internal(subdir_fd, &fst, uid, gid, mask)?;
        } else {
            chown_one(path_fd.as_fd(), &fst, uid, gid, mask)?;
        }
    }
    chown_one(d.as_fd(), st, uid, gid, mask)
}

/// The top directory stands for all below it: if that is right we do not descend.
fn is_done(st: &FileStat, uid: libc::uid_t, gid: libc::gid_t, mask: libc::mode_t) -> bool {
    (!uid_is_valid(uid) || st.st_uid == uid)
        && (!gid_is_valid(gid) || st.st_gid == gid)
        && st.st_mode & !mask & 0o7777 == 0
}

fn is_nothing(uid: libc::uid_t, gid: libc::gid_t, mask: libc::mode_t) -> bool {
    !uid_is_valid(uid) && !gid_is_valid(gid) && mask & 0o7777 == 0o7777
}

/// Changes the owner of a whole tree, drops ACLs, and clears the mode bits that are not in `mask`.
/// Whether something was changed is returned.
pub fn path_chown_recursive(
    path: &str,
    uid: libc::uid_t,
    gid: libc::gid_t,
    mask: libc::mode_t,
    follow: bool,
) -> Result<bool> {
    let nofollow = if follow {
        OFlag::empty()
    } else {
        OFlag::O_NOFOLLOW
    };
    let flags =
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOATIME | nofollow;
    let fd = open(path, flags, Mode::empty())?;
    if is_nothing(uid, gid, mask) {
        return Ok(false);
    }
    let st = fstat(&fd)?;
    if is_done(&st, uid, gid, mask) {
        return Ok(false);
    }
    chown_recursive_internal(fd, &st, uid, gid, mask)?;
    Ok(true)
}

pub fn fd_chown_recursive(
    fd: BorrowedFd,
    uid: libc::uid_t,
    gid: libc::gid_t,
    mask: libc::mode_t,
) -> Result<bool> {
    let st = fstat(fd)?;
    stat_verify_directory(&st)?;
    if is_nothing(uid, gid, mask) || is_done(&st, uid, gid, mask) {
        return Ok(false);
    }
    chown_recursive_internal(fd_dup(fd)?, &st, uid, gid, mask)?;
    Ok(true)
}

#[cfg(test)]
#[path = "tests/chown_recursive.rs"]
mod tests;
