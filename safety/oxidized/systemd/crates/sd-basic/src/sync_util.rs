use crate::fd_util::{fd_get_path, fd_is_opath, is_fdcwd};
use crate::fs_util::open_parent;
use crate::{Errno, Result};
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, fstat};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

fn fsync(fd: BorrowedFd) -> Result {
    nix::unistd::fsync(fd)
}

/// Syncs the directory an open file is in, or the parent of a directory. `ENOTTY` for anything
/// that is not a directory, regular file or `O_PATH` descriptor. Without /proc/ this does nothing
/// for files.
pub fn fsync_directory_of_file(fd: BorrowedFd) -> Result {
    let st = fstat(fd)?;
    let dfd = match st.st_mode & libc::S_IFMT {
        libc::S_IFDIR => openat(
            fd,
            "..",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?,
        t => {
            if t != libc::S_IFREG && !fd_is_opath(fd)? {
                return Err(Errno::ENOTTY);
            }
            let path = match fd_get_path(fd) {
                Err(Errno::ENOSYS) => {
                    log_debug_errno!(
                        Errno::ENOSYS,
                        "Failed to query /proc/self/fd/{}, ignoring",
                        fd.as_raw_fd()
                    );
                    return Ok(());
                }
                Err(e) => {
                    return Err(log_debug_errno!(
                        e,
                        "Failed to query /proc/self/fd/{}",
                        fd.as_raw_fd()
                    ));
                }
                Ok(path) => path,
            };
            if !path.starts_with('/') {
                return Err(Errno::EINVAL);
            }
            open_parent(&path, OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW, Mode::empty())?
        }
    };
    fsync(dfd.as_fd())
}

/// Syncs both the file and its directory, if it is in one.
pub fn fsync_full(fd: BorrowedFd) -> Result {
    let r = fsync(fd);
    let q = fsync_directory_of_file(fd);
    r?;
    match q {
        Err(Errno::ENOTTY) => Ok(()),
        q => q,
    }
}

fn open_or_dot(at_fd: BorrowedFd, path: &str, flags: OFlag) -> Result<Option<OwnedFd>> {
    if !path.is_empty() {
        return openat(
            at_fd,
            path,
            flags | OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
            Mode::empty(),
        )
        .map(Some);
    }
    if !is_fdcwd(at_fd) {
        return Ok(None);
    }
    open(
        ".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map(Some)
}

/// An empty path means the descriptor itself, here and below.
pub fn fsync_path_at(at_fd: BorrowedFd, path: &str) -> Result {
    let opened = open_or_dot(at_fd, path, OFlag::empty())?;
    fsync(opened.as_ref().map_or(at_fd, |fd| fd.as_fd()))
}

pub fn fsync_parent_at(at_fd: BorrowedFd, path: &str) -> Result {
    if path.is_empty() {
        if !is_fdcwd(at_fd) {
            return fsync_directory_of_file(at_fd);
        }
        let fd = open(
            "..",
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        return fsync(fd.as_fd());
    }
    let fd = openat(
        at_fd,
        path,
        OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        Mode::empty(),
    )?;
    fsync_directory_of_file(fd.as_fd())
}

pub fn fsync_path_and_parent_at(at_fd: BorrowedFd, path: &str) -> Result {
    let opened = open_or_dot(at_fd, path, OFlag::O_NOFOLLOW)?;
    fsync_full(opened.as_ref().map_or(at_fd, |fd| fd.as_fd()))
}

pub fn syncfs_path(at_fd: BorrowedFd, path: &str) -> Result {
    let opened = open_or_dot(at_fd, path, OFlag::empty())?;
    nix::unistd::syncfs(opened.as_ref().map_or(at_fd, |fd| fd.as_fd()))
}

#[cfg(test)]
#[path = "tests/sync_util.rs"]
mod tests;
