//! `src/shared/data-fd-util.c`: copies of files that do not depend on the original.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::fstat;
use nix::unistd::{Whence, lseek};

use crate::copy::{CopyFlags, copy_bytes};
use crate::fd_util::fd_reopen;
use crate::fs_util::var_tmp_dir;
use crate::memfd_util::{memfd_create_wrapper, memfd_new_full, memfd_set_sealed};
use crate::tmpfile_util::open_tmpfile_unlinkable;
use crate::{Errno, Result};

/// Up to this a copy is in memory, up to the next limit it is in /tmp, and beyond that in /var/tmp.
const DATA_FD_MEMORY_LIMIT: u64 = 64 * 1024;
const DATA_FD_TMP_LIMIT: u64 = 1024 * 1024;

fn rewind(fd: BorrowedFd) -> Result {
    if lseek(fd, 0, Whence::SeekSet)? == 0 {
        Ok(())
    } else {
        Err(Errno::EIO)
    }
}

/// A read-only copy of what is left to read from a file, socket, pipe or character device.
pub fn copy_data_fd(fd: BorrowedFd) -> Result<OwnedFd> {
    let st = fstat(fd)?;
    let kind = st.st_mode & libc::S_IFMT;
    match kind {
        libc::S_IFREG | libc::S_IFSOCK | libc::S_IFIFO | libc::S_IFCHR => {}
        libc::S_IFDIR => return Err(Errno::EISDIR),
        libc::S_IFLNK => return Err(Errno::ELOOP),
        _ => return Err(Errno::EBADFD),
    }
    // Only a hint: many files in /proc/ and /sys/ claim to be empty and are not.
    let may_fit = |limit| kind != libc::S_IFREG || (st.st_size as u64) < limit;
    let to_tmp = |directory: Option<&str>| {
        open_tmpfile_unlinkable(directory, OFlag::O_RDWR | OFlag::O_CLOEXEC)
    };
    let finish = |fd: OwnedFd| fd_reopen(fd.as_fd(), OFlag::O_RDONLY | OFlag::O_CLOEXEC);

    // What was read already when it turned out to be too much for the place.
    let mut partial: Option<OwnedFd> = None;
    if may_fit(DATA_FD_MEMORY_LIMIT) {
        let copy = memfd_new_full(Some("data-fd"), libc::MFD_ALLOW_SEALING)?;
        let more = copy_bytes(fd, copy.as_fd(), DATA_FD_MEMORY_LIMIT, CopyFlags::empty())?;
        rewind(copy.as_fd())?;
        if !more {
            memfd_set_sealed(copy.as_fd())?;
            return Ok(copy);
        }
        partial = Some(copy);
    }

    let take_over = |partial: &Option<OwnedFd>, to: &OwnedFd| match partial {
        Some(p) => copy_bytes(p.as_fd(), to.as_fd(), u64::MAX, CopyFlags::empty()).map(drop),
        None => Ok(()),
    };
    if may_fit(DATA_FD_TMP_LIMIT) {
        let tmp = to_tmp(None)?;
        take_over(&partial, &tmp)?;
        if !copy_bytes(
            fd,
            tmp.as_fd(),
            DATA_FD_TMP_LIMIT - DATA_FD_MEMORY_LIMIT,
            CopyFlags::empty(),
        )? {
            return finish(tmp);
        }
        rewind(tmp.as_fd())?;
        partial = Some(tmp);
    }

    let tmp = to_tmp(Some(&var_tmp_dir()?))?;
    take_over(&partial, &tmp)?;
    copy_bytes(fd, tmp.as_fd(), u64::MAX, CopyFlags::empty())?;
    finish(tmp)
}

/// Unlike [`copy_data_fd`] this is certain to be a memfd, and so a regular file that can be read at any offset. With
/// the access mode in `mode`, sealed if that is read-only.
pub fn memfd_clone_fd(fd: BorrowedFd, name: &str, mode: OFlag) -> Result<OwnedFd> {
    let st = fstat(fd)?;
    let ro = mode & OFlag::O_ACCMODE == OFlag::O_RDONLY;
    let mut flags = if st.st_mode & 0o111 != 0 {
        libc::MFD_EXEC
    } else {
        libc::MFD_NOEXEC_SEAL
    };
    if ro || mode.contains(OFlag::O_CLOEXEC) {
        flags |= libc::MFD_CLOEXEC;
    }
    if ro {
        flags |= libc::MFD_ALLOW_SEALING;
    }
    let mfd = memfd_create_wrapper(name, flags)?;
    copy_bytes(fd, mfd.as_fd(), u64::MAX, CopyFlags::empty())?;
    if ro {
        memfd_set_sealed(mfd.as_fd())?;
        return fd_reopen(mfd.as_fd(), mode);
    }
    rewind(mfd.as_fd())?;
    Ok(mfd)
}

#[cfg(test)]
#[path = "tests/data_fd_util.rs"]
mod tests;
