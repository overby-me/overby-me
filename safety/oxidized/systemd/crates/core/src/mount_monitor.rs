//! Notices changes of the mount table: with libmount, which also knows when mount(8) has changed the options that only userspace
//! knows about, and without it from the kernel alone.

use std::os::fd::{AsFd, BorrowedFd};

use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use sd_basic::errno::errno_of;
use sd_basic::libmount_util::LibMountMonitor;
use sd_basic::{Errno, Result, log_error_errno};

pub enum MountMonitor {
    LibMount(LibMountMonitor),
    Kernel(KernelMonitor),
}

impl MountMonitor {
    /// Logs what fails.
    pub fn new() -> Result<Self> {
        match LibMountMonitor::new() {
            Err(Errno::EOPNOTSUPP) => KernelMonitor::new().map(Self::Kernel).map_err(|e| {
                log_error_errno!(e, "Failed to enable watching of kernel mount events")
            }),
            r => r.map(Self::LibMount),
        }
    }

    /// To be watched for `EPOLLIN`.
    pub fn fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::LibMount(m) => m.fd(),
            Self::Kernel(m) => m.epoll.0.as_fd(),
        }
    }

    /// Takes one change. False if there is none left.
    pub fn next_change(&mut self) -> Result<bool> {
        match self {
            Self::LibMount(m) => m.next_change(),
            Self::Kernel(m) => m.next_change(),
        }
    }
}

pub struct KernelMonitor {
    epoll: Epoll,
    /// Only open to be watched by `epoll`.
    _mountinfo: std::fs::File,
}

impl KernelMonitor {
    fn new() -> Result<Self> {
        let mountinfo = std::fs::File::open("/proc/self/mountinfo").map_err(|e| errno_of(&e))?;
        let epoll = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)?;
        // The file is always readable. With EPOLLET we only hear of it after a change, whereas asking for
        // EPOLLPRI does not work: whoever polls first takes the event, and that is the epoll around ours.
        epoll.add(
            &mountinfo,
            EpollEvent::new(EpollFlags::EPOLLIN | EpollFlags::EPOLLET, 0),
        )?;
        let mut monitor = Self {
            epoll,
            _mountinfo: mountinfo,
        };
        while monitor.next_change()? {}
        Ok(monitor)
    }

    fn next_change(&mut self) -> Result<bool> {
        let mut events = [EpollEvent::empty()];
        Ok(self.epoll.wait(&mut events, EpollTimeout::ZERO)? > 0)
    }
}
