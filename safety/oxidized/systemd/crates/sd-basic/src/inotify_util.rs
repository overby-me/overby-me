use crate::fd_util::{format_proc_fd_path, proc_fd_enoent_errno};
use crate::path_util::NAME_MAX;
use crate::{Errno, Result};
use std::ffi::CString;
use std::mem::size_of;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

/// Room for an event with the longest possible name, or for several with shorter ones.
pub const INOTIFY_EVENT_MAX: usize = size_of::<libc::inotify_event>() + NAME_MAX + 1;

/// `struct inotify_event`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InotifyEvent<'a> {
    pub wd: i32,
    pub mask: u32,
    pub cookie: u32,
    /// The file in the watched directory, empty for events of the watched inode itself.
    pub name: &'a [u8],
}

fn split_event(buffer: &[u8]) -> Option<(libc::inotify_event, &[u8], &[u8])> {
    let (header, rest) = buffer.split_at_checked(size_of::<libc::inotify_event>())?;
    // SAFETY: these are as many bytes as the struct has, and it is valid with any contents.
    let e = unsafe {
        header
            .as_ptr()
            .cast::<libc::inotify_event>()
            .read_unaligned()
    };
    let (name, rest) = rest.split_at_checked(e.len as usize)?;
    Some((e, name, rest))
}

/// The events in what a `read()` returned, upstream's `FOREACH_INOTIFY_EVENT_FULL()`. If there is
/// something invalid that is logged at `log_level`, and ends the iteration.
pub fn inotify_events(buffer: &[u8], log_level: i32) -> impl Iterator<Item = InotifyEvent<'_>> {
    let mut rest = buffer;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let event = split_event(rest);
        rest = event.map_or(&[], |(_, _, tail)| tail);
        let Some((e, name, _)) = event else {
            log_full!(log_level, "Received invalid inotify event, ignoring.");
            return None;
        };
        // Padded with NUL bytes.
        let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        Some(InotifyEvent {
            wd: e.wd,
            mask: e.mask,
            cookie: e.cookie,
            name: &name[..len],
        })
    })
}

/// `flags` are `IN_NONBLOCK` and `IN_CLOEXEC`.
pub fn inotify_init1(flags: i32) -> Result<OwnedFd> {
    // SAFETY: no memory of ours is involved.
    let fd = Errno::result(unsafe { libc::inotify_init1(flags) })?;
    // SAFETY: a new descriptor that nobody else knows of.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Returns the watch descriptor.
pub fn inotify_add_watch(fd: BorrowedFd, path: &str, mask: u32) -> Result<i32> {
    let path = CString::new(path).map_err(|_e| Errno::EINVAL)?;
    // SAFETY: the path outlives the call.
    Errno::result(unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), mask) })
}

/// Watches the inode that a descriptor refers to.
pub fn inotify_add_watch_fd(fd: BorrowedFd, what: BorrowedFd, mask: u32) -> Result<i32> {
    match inotify_add_watch(fd, &format_proc_fd_path(what), mask) {
        Err(Errno::ENOENT) => Err(proc_fd_enoent_errno()),
        r => r,
    }
}

pub fn inotify_add_watch_and_warn(fd: BorrowedFd, path: &str, mask: u32) -> Result<i32> {
    inotify_add_watch(fd, path, mask).map_err(|e| {
        if e == Errno::ENOSPC {
            return crate::log_full_errno_field!(
                crate::log::LOG_ERR,
                e,
                "Failed to add a watch for {path}: inotify watch limit reached"
            );
        }
        log_error_errno!(e, "Failed to add a watch for {path}")
    })
}

#[cfg(test)]
#[path = "tests/inotify_util.rs"]
mod tests;
