//! Notices changes of the mount table, in place of libmount's `mnt_monitor`
//! with its kernel and userspace parts enabled.
//!
//! mount(8) writes the options that only userspace knows about to
//! /run/mount/utab, and then closes /run/mount/utab.event to tell us.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify, WatchDescriptor};
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_of;
use sd_basic::{Errno, Result};

const KERNEL: u64 = 0;
const USERSPACE: u64 = 1;

pub struct MountMonitor {
    epoll: Epoll,
    /// Only open to be watched by `epoll`.
    _mountinfo: std::fs::File,
    inotify: Inotify,
    event_file: String,
    /// The event file, or as long as that does not exist the closest
    /// directory above it.
    watched: Option<String>,
}

impl MountMonitor {
    pub fn new() -> Result<Self> {
        let utab = secure_getenv("LIBMOUNT_UTAB").unwrap_or_else(|| "/run/mount/utab".to_owned());
        Self::new_for(&format!("{utab}.event"))
    }

    fn new_for(event_file: &str) -> Result<Self> {
        let mountinfo = std::fs::File::open("/proc/self/mountinfo").map_err(|e| errno_of(&e))?;
        let mut monitor = Self {
            epoll: Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)?,
            _mountinfo: mountinfo,
            inotify: Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)?,
            event_file: event_file.to_owned(),
            watched: None,
        };
        monitor.add_watch()?;

        // The file is always readable. With EPOLLET we only hear of it after a change, whereas asking for
        // EPOLLPRI does not work: whoever polls first takes the event, and that is the epoll around ours.
        let kernel = EpollEvent::new(EpollFlags::EPOLLIN | EpollFlags::EPOLLET, KERNEL);
        monitor.epoll.add(&monitor._mountinfo, kernel)?;
        while monitor.wait()?.is_some() {}
        monitor.epoll.add(
            monitor.inotify.as_fd(),
            EpollEvent::new(EpollFlags::EPOLLIN, USERSPACE),
        )?;
        Ok(monitor)
    }

    /// To be watched for `EPOLLIN`.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.epoll.0.as_fd()
    }

    fn wait(&self) -> Result<Option<u64>> {
        let mut events = [EpollEvent::empty()];
        let n = self.epoll.wait(&mut events, EpollTimeout::ZERO)?;
        Ok((n > 0).then(|| events[0].data()))
    }

    /// Watches the event file, or the directory in which it, or the next
    /// directory on the way to it, will show up. Returns whether the event
    /// file is there now, and the new watch, if any.
    fn add_watch(&mut self) -> Result<(bool, Option<WatchDescriptor>)> {
        if self.watched.as_deref() == Some(&self.event_file) {
            return Ok((false, None));
        }
        let flags = AddWatchFlags::IN_CLOSE_WRITE | AddWatchFlags::IN_DELETE_SELF;
        match self.inotify.add_watch(self.event_file.as_str(), flags) {
            Err(Errno::ENOENT) => {}
            wd => {
                let wd = wd?;
                self.watched = Some(self.event_file.clone());
                return Ok((true, Some(wd)));
            }
        }

        let mut path = self.event_file.as_str();
        while let Some((directory, _)) = path.rsplit_once('/').filter(|(d, _)| !d.is_empty()) {
            if self.watched.as_deref() == Some(directory) {
                break;
            }
            let flags =
                AddWatchFlags::IN_CREATE | AddWatchFlags::IN_ISDIR | AddWatchFlags::IN_DELETE_SELF;
            match self.inotify.add_watch(directory, flags) {
                Err(Errno::ENOENT) => path = directory,
                wd => {
                    let wd = wd?;
                    self.watched = Some(directory.to_owned());
                    return Ok((false, Some(wd)));
                }
            }
        }
        Ok((false, None))
    }

    /// Reads all inotify events. False if they are only about directories.
    fn process_userspace_events(&mut self) -> bool {
        let mut changed = false;
        while let Ok(events) = self.inotify.read_events() {
            for event in events {
                if event.mask.contains(AddWatchFlags::IN_CLOSE_WRITE) {
                    changed = true;
                    continue;
                }
                if event.mask.contains(AddWatchFlags::IN_DELETE_SELF) {
                    self.watched = None;
                }
                if let Ok((is_there, wd)) = self.add_watch() {
                    changed |= is_there;
                    if wd.is_some_and(|wd| wd != event.wd) {
                        let _ = self.inotify.rm_watch(event.wd);
                    }
                }
            }
        }
        changed
    }

    /// Takes one change. False if there is none left.
    pub fn next_change(&mut self) -> Result<bool> {
        loop {
            match self.wait()? {
                None => return Ok(false),
                Some(KERNEL) => return Ok(true),
                Some(_) if self.process_userspace_events() => return Ok(true),
                Some(_) => {}
            }
        }
    }
}

impl std::fmt::Debug for MountMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MountMonitor({})", self.epoll.0.as_raw_fd())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_file() {
        let top = std::env::temp_dir().join(format!("test-mount-monitor.{}", std::process::id()));
        std::fs::create_dir(&top).unwrap();
        let path = |p: &str| top.join(p).to_str().unwrap().to_owned();
        let mut m = MountMonitor::new_for(&path("mount/utab.event")).unwrap();
        assert_eq!(m.watched.as_deref(), top.to_str());

        // Neither other files nor the directory mean that something was mounted.
        std::fs::write(path("other"), "").unwrap();
        std::fs::create_dir(path("mount")).unwrap();
        assert_eq!(m.next_change(), Ok(false));
        assert_eq!(m.watched, Some(path("mount")));
        std::fs::write(path("mount/utab.lock"), "").unwrap();
        assert_eq!(m.next_change(), Ok(false));

        for _ in 0..2 {
            std::fs::write(path("mount/utab.event"), "").unwrap();
            assert_eq!(m.next_change(), Ok(true));
            assert_eq!(m.next_change(), Ok(false));
        }

        // It is found again after somebody has removed everything.
        std::fs::remove_dir_all(path("mount")).unwrap();
        assert_eq!(m.next_change(), Ok(false));
        std::fs::create_dir(path("mount")).unwrap();
        std::fs::write(path("mount/utab.event"), "").unwrap();
        while m.watched != Some(path("mount/utab.event")) {
            m.next_change().unwrap();
        }
        while m.next_change().unwrap() {}
        std::fs::write(path("mount/utab.event"), "").unwrap();
        assert_eq!(m.next_change(), Ok(true));
        std::fs::remove_dir_all(&top).unwrap();
    }
}
