//! Notices changes of the mount table, and when mount(8) has changed the options that only userspace knows about: `struct
//! libmnt_monitor` of util-linux 2.42 (Copyright (C) 2014-2025 Karel Zak, LGPL-2.1-or-later).

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::Path;

use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::unistd::read;
use sd_basic::errno::errno_of;
use sd_basic::inotify_util::{INOTIFY_EVENT_MAX, inotify_add_watch, inotify_events, inotify_init1};
use sd_basic::libmount_util::utab_path;
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, log_error_errno};

const KERNEL: u64 = 0;
const USERSPACE: u64 = 1;

pub struct MountMonitor {
    epoll: Epoll,
    /// Only open to be watched by `epoll`.
    _mountinfo: File,
    utab: UtabMonitor,
}

impl MountMonitor {
    /// Logs what fails.
    pub fn new() -> Result<Self> {
        Self::open(&utab_path())
            .map_err(|e| log_error_errno!(e, "Failed to acquire watch file descriptor"))
    }

    fn open(utab: &str) -> Result<Self> {
        let mountinfo = File::open("/proc/self/mountinfo").map_err(|e| errno_of(&e))?;
        let utab = UtabMonitor::new(utab)?;
        let epoll = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)?;
        // The file is always readable. With EPOLLET we only hear of it after a change, whereas asking for
        // EPOLLPRI does not work: whoever polls first takes the event, and that is the epoll around ours.
        epoll.add(
            &mountinfo,
            EpollEvent::new(EpollFlags::EPOLLIN | EpollFlags::EPOLLET, KERNEL),
        )?;
        let mut events = [EpollEvent::empty()];
        while epoll.wait(&mut events, EpollTimeout::ZERO)? > 0 {}
        epoll.add(&utab.fd, EpollEvent::new(EpollFlags::EPOLLIN, USERSPACE))?;
        Ok(Self {
            epoll,
            _mountinfo: mountinfo,
            utab,
        })
    }

    /// To be watched for `EPOLLIN`.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.epoll.0.as_fd()
    }

    /// Takes one change. False if there is none left.
    pub fn next_change(&mut self) -> Result<bool> {
        let mut events = [EpollEvent::empty()];
        while self.epoll.wait(&mut events, EpollTimeout::ZERO)? > 0 {
            if events[0].data() == KERNEL || self.utab.process()? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// mount(8) closes the file `utab.event` whenever it has written a new `utab`. As long as that file does not exist the closest
/// directory above it that does is watched.
struct UtabMonitor {
    fd: OwnedFd,
    /// `utab.event`
    file: String,
    /// The watch, and the file or directory that it is for.
    watched: Option<(i32, String)>,
}

impl UtabMonitor {
    fn new(utab: &str) -> Result<Self> {
        let mut monitor = Self {
            fd: inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)?,
            file: format!("{utab}.event"),
            watched: None,
        };
        monitor.watch()?;
        Ok(monitor)
    }

    /// Returns whether it is the file that is watched now, and was not before.
    fn watch(&mut self) -> Result<bool> {
        'again: loop {
            for path in Path::new(&self.file).ancestors() {
                let Some(path) = path.to_str().filter(|p| !p.is_empty()) else {
                    break;
                };
                if self.watched.as_ref().is_some_and(|(_, p)| p == path) {
                    return Ok(false);
                }
                let is_file = path == self.file;
                let event = if is_file {
                    libc::IN_CLOSE_WRITE
                } else {
                    libc::IN_CREATE
                };
                let mask = event | libc::IN_DELETE_SELF;
                let wd = match inotify_add_watch(self.fd.as_fd(), path, mask) {
                    Err(Errno::ENOENT) => continue,
                    r => r?,
                };
                let new = Some((wd, path.to_owned()));
                if let Some((old, _)) = std::mem::replace(&mut self.watched, new) {
                    // SAFETY: no memory is involved. It may be gone already.
                    unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), old) };
                }
                if is_file {
                    return Ok(true);
                }
                // What is in there may have been created before it was watched.
                continue 'again;
            }
            return Ok(false);
        }
    }

    /// Takes all events. Returns whether one of them means that `utab` has changed.
    fn process(&mut self) -> Result<bool> {
        let mut is_changed = false;
        let mut buffer = [0; 16 * INOTIFY_EVENT_MAX];
        loop {
            let n = match read(&self.fd, &mut buffer) {
                Err(Errno::EAGAIN) => return Ok(is_changed),
                Err(Errno::EINTR) => continue,
                r => r?,
            };
            for event in inotify_events(&buffer[..n], LOG_DEBUG) {
                if event.mask & (libc::IN_CLOSE_WRITE | libc::IN_Q_OVERFLOW) != 0 {
                    is_changed = true;
                    continue;
                }
                if event.mask & (libc::IN_DELETE_SELF | libc::IN_IGNORED) != 0 {
                    self.watched.take_if(|(wd, _)| *wd == event.wd);
                }
                // If the file is new it has been written already, or will be soon.
                is_changed |= self.watch()?;
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/mount_monitor.rs"]
mod tests;
