//! `src/shared/barrier.c`: synchronisation of two processes, where the death of one counts as an
//! abort for the other.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use nix::fcntl::OFlag;

use crate::errno::errno_is_transient;
use crate::io_util::ppoll_usec;
use crate::time::USEC_INFINITY;
use crate::{Errno, Result};

const SINGLE: u64 = 1;
const ABORTION: u64 = i64::MAX as u64;
// The order matters: waiting for a value means waiting for one that is not larger.
const WE_ABORTED: i64 = i64::MIN + 1;
const THEY_ABORTED: i64 = i64::MIN + 2;
const I_ABORTED: i64 = i64::MIN + 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarrierRole {
    Parent,
    Child,
}

/// Both sides inherit it from before the fork and then call [`Barrier::set_role`] once.
#[derive(Debug)]
pub struct Barrier {
    me: OwnedFd,
    them: OwnedFd,
    pipe: [Option<OwnedFd>; 2],
    barriers: i64,
}

fn eventfd() -> Result<OwnedFd> {
    use nix::sys::eventfd::{EfdFlags, EventFd};
    Ok(EventFd::from_flags(EfdFlags::EFD_CLOEXEC | EfdFlags::EFD_NONBLOCK)?.into())
}

impl Barrier {
    /// `barrier_create()`
    pub fn new() -> Result<Self> {
        let (r, w) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)?;
        Ok(Self {
            me: eventfd()?,
            them: eventfd()?,
            pipe: [Some(r), Some(w)],
            barriers: 0,
        })
    }

    /// # Panics
    ///
    /// If called a second time.
    pub fn set_role(&mut self, role: BarrierRole) {
        assert!(
            self.pipe.iter().all(Option::is_some),
            "the role of a barrier is set only once"
        );
        match role {
            BarrierRole::Parent => self.pipe[1] = None,
            BarrierRole::Child => {
                self.pipe[0] = None;
                std::mem::swap(&mut self.me, &mut self.them);
            }
        }
    }

    pub fn i_aborted(&self) -> bool {
        matches!(self.barriers, I_ABORTED | WE_ABORTED)
    }

    pub fn they_aborted(&self) -> bool {
        matches!(self.barriers, THEY_ABORTED | WE_ABORTED)
    }

    pub fn is_aborted(&self) -> bool {
        self.i_aborted() || self.they_aborted()
    }

    /// Closing the pipe makes the other side see an abort, too.
    fn fail(&mut self) {
        self.pipe = [None, None];
        self.barriers = WE_ABORTED;
    }

    fn write(&mut self, buf: u64) {
        if self.i_aborted() {
            return;
        }
        let r = loop {
            match nix::unistd::write(&self.me, &buf.to_ne_bytes()) {
                Err(e) if errno_is_transient(e) => {}
                r => break r,
            }
        };
        if r != Ok(8) {
            return self.fail();
        }
        if buf >= ABORTION {
            self.barriers = if self.they_aborted() {
                WE_ABORTED
            } else {
                I_ABORTED
            };
        } else if !self.is_aborted() {
            self.barriers += buf as i64;
        }
    }

    fn read_one(&self) -> Result<Option<u64>> {
        let hup = self
            .pipe
            .iter()
            .flatten()
            .next()
            .map_or(-1, |fd| fd.as_raw_fd());
        let mut pfd = [
            libc::pollfd {
                fd: hup,
                events: libc::POLLHUP,
                revents: 0,
            },
            libc::pollfd {
                fd: self.them.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        match ppoll_usec(&mut pfd, USEC_INFINITY) {
            Err(Errno::EINTR) => return Ok(None),
            r => r?,
        };
        if pfd[1].revents != 0 {
            let mut buf = [0u8; 8];
            return match nix::unistd::read(self.them.as_fd(), &mut buf) {
                Err(e) if errno_is_transient(e) => Ok(None),
                Ok(8) => Ok(Some(u64::from_ne_bytes(buf))),
                Ok(_) => Err(Errno::EIO),
                Err(e) => Err(e),
            };
        }
        // Only looked at if there is no barrier left to read, so that an exit does not hide one.
        Ok(
            (pfd[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0)
                .then_some(ABORTION),
        )
    }

    fn read(&mut self, comp: i64) {
        if self.they_aborted() {
            return;
        }
        while self.barriers > comp {
            let buf = match self.read_one() {
                Ok(None) => continue,
                Ok(Some(buf)) => buf,
                Err(_) => return self.fail(),
            };
            if buf >= ABORTION {
                self.barriers = if self.i_aborted() {
                    WE_ABORTED
                } else {
                    THEY_ABORTED
                };
            } else if !self.is_aborted() {
                self.barriers -= buf as i64;
            }
        }
    }

    /// `false` if either side aborted already.
    pub fn place(&mut self) -> bool {
        if self.is_aborted() {
            return false;
        }
        self.write(SINGLE);
        true
    }

    /// `false` if the other side aborted already.
    pub fn abort(&mut self) -> bool {
        self.write(ABORTION);
        !self.they_aborted()
    }

    /// Waits for any barrier of the other side. `false` if either side aborted, as for the others.
    pub fn wait_next(&mut self) -> bool {
        if self.is_aborted() {
            return false;
        }
        self.read(self.barriers - 1);
        !self.is_aborted()
    }

    pub fn wait_abortion(&mut self) -> bool {
        self.read(THEY_ABORTED);
        !self.i_aborted()
    }

    /// Like `wait_next()`, but returns at once if the other side has placed as many as we did.
    pub fn sync_next(&mut self) -> bool {
        if self.is_aborted() {
            return false;
        }
        self.read((self.barriers - 1).max(0));
        !self.is_aborted()
    }

    /// Waits until the other side has placed as many barriers as we did.
    pub fn sync(&mut self) -> bool {
        if self.is_aborted() {
            return false;
        }
        self.read(0);
        !self.is_aborted()
    }

    pub fn place_and_sync(&mut self) -> bool {
        self.place();
        self.sync()
    }
}

#[cfg(test)]
#[path = "tests/barrier.rs"]
mod tests;
