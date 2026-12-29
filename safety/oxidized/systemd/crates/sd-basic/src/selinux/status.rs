//! `sestatus.c`: a page of the kernel with the mode and the number of the policy, which is read without a system call. Where the policy
//! does not let us have it, messages over netlink say the same.

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::{NonNull, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering, fence};

use nix::sys::socket::{NetlinkAddr, bind, recvfrom};

use super::access::{policy_was_loaded, set_enforcing};
use super::{interface, io, lock, security_getenforce};
use crate::{Errno, Result};

const PAGE: usize = 4096;

const NLMSG_HDRLEN: usize = 16;
const SELNL_GRP_AVC: u32 = 1;
const SELNL_MSG_SETENFORCE: u16 = 0x10;
const SELNL_MSG_POLICYLOAD: u16 = 0x11;

/// `struct selinux_status_t`: version, sequence, enforcing, policyload, deny_unknown.
struct Page(NonNull<AtomicU32>);

// SAFETY: the page is only read, and stays until it is dropped.
unsafe impl Send for Page {}

impl Page {
    fn open() -> Result<Self> {
        let file = io(File::open(interface("status")?))?;
        // SAFETY: a new mapping, which nobody can write to but the kernel.
        let p = unsafe {
            libc::mmap(
                null_mut(),
                PAGE,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(Errno::last());
        }
        NonNull::new(p.cast()).map(Self).ok_or(Errno::ENOMEM)
    }

    fn load(&self, n: usize) -> u32 {
        // SAFETY: `n` is below 5, and the kernel fills a page.
        let field = unsafe { self.0.add(n) };
        // SAFETY: it is mapped as long as `self` is there.
        unsafe { field.as_ref() }.load(Ordering::Acquire)
    }

    /// Odd while the kernel changes something, which never takes long.
    fn sequence(&self) -> u32 {
        loop {
            let n = self.load(1);
            fence(Ordering::SeqCst);
            if n & 1 == 0 {
                return n;
            }
            std::thread::yield_now();
        }
    }

    /// Sequence, mode and number of the policy, all of the same moment
    fn read(&self) -> Seen {
        let mut sequence = self.sequence();
        loop {
            let (enforcing, policyload) = (self.load(2) != 0, self.load(3));
            fence(Ordering::SeqCst);
            let now = self.sequence();
            if now == sequence {
                return Seen {
                    sequence,
                    enforcing,
                    policyload,
                };
            }
            sequence = now;
        }
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        // SAFETY: what open() has mapped, and nobody has it after this.
        unsafe { libc::munmap(self.0.as_ptr().cast(), PAGE) };
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Seen {
    sequence: u32,
    enforcing: bool,
    policyload: u32,
}

struct Netlink {
    socket: OwnedFd,
    seen: Seen,
}

impl Netlink {
    fn open() -> Result<Self> {
        // SAFETY: takes numbers.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                libc::NETLINK_SELINUX,
            )
        };
        Errno::result(fd)?;
        // SAFETY: just opened, and ours.
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        let this = Self {
            socket,
            seen: Seen {
                enforcing: security_getenforce().unwrap_or(true),
                ..Seen::default()
            },
        };
        bind(this.socket.as_raw_fd(), &NetlinkAddr::new(0, SELNL_GRP_AVC))?;
        Ok(this)
    }

    /// Takes in what has happened since the last call.
    fn check(&mut self) -> Result {
        let mut buf = [0; 1024];
        loop {
            let (n, from) = match recvfrom::<NetlinkAddr>(self.socket.as_raw_fd(), &mut buf) {
                Err(Errno::EAGAIN) => return Ok(()),
                Err(Errno::EINTR) => continue,
                r => r?,
            };
            // Only the kernel may say this.
            if from.is_none_or(|a| a.pid() == 0) {
                self.process(&buf[..n]);
            }
        }
    }

    fn process(&mut self, message: &[u8]) {
        let number = |at: usize| {
            let bytes = message.get(at..at + 4)?;
            Some(u32::from_ne_bytes(bytes.try_into().ok()?))
        };
        let (Some(len), Some(value)) = (number(0), number(NLMSG_HDRLEN)) else {
            return;
        };
        if len as usize > message.len() || (len as usize) < NLMSG_HDRLEN + 4 {
            return;
        }
        match u16::from_ne_bytes([message[4], message[5]]) {
            SELNL_MSG_SETENFORCE => {
                self.seen.enforcing = value != 0;
                set_enforcing(value != 0);
            }
            SELNL_MSG_POLICYLOAD => {
                self.seen.policyload = value;
                policy_was_loaded(value);
            }
            _ => return,
        }
        self.seen.sequence = self.seen.sequence.wrapping_add(2);
    }
}

enum Source {
    Page(Page),
    Netlink(Netlink),
}

struct Status {
    source: Source,
    /// Of the last call of [`selinux_status_updated`]
    last: Option<Seen>,
    last_policyload: u32,
}

static STATUS: Mutex<Option<Status>> = Mutex::new(None);

impl Status {
    fn read(&mut self) -> Result<Seen> {
        match &mut self.source {
            Source::Page(page) => Ok(page.read()),
            Source::Netlink(netlink) => {
                netlink.check()?;
                Ok(netlink.seen)
            }
        }
    }
}

/// Returns whether there is a page. Otherwise netlink is used, if that is wanted.
pub fn selinux_status_open(fallback: bool) -> Result<bool> {
    let mut status = lock(&STATUS);
    if let Some(status) = &*status {
        return Ok(matches!(status.source, Source::Page(_)));
    }
    let (source, last_policyload) = match Page::open() {
        Ok(page) => {
            let policyload = page.read().policyload;
            (Source::Page(page), policyload)
        }
        Err(e) if e == Errno::ENOENT && super::system(|s| s.mount.is_none()) => return Err(e),
        Err(e) => {
            if !fallback {
                return Err(e);
            }
            (Source::Netlink(Netlink::open()?), 0)
        }
    };
    let have_page = matches!(source, Source::Page(_));
    *status = Some(Status {
        source,
        last: None,
        last_policyload,
    });
    Ok(have_page)
}

pub fn selinux_status_close() {
    *lock(&STATUS) = None;
}

fn read_status() -> Result<Seen> {
    lock(&STATUS).as_mut().ok_or(Errno::EINVAL)?.read()
}

pub fn selinux_status_getenforce() -> Result<bool> {
    read_status().map(|s| s.enforcing)
}

/// How often a policy was loaded. Only good for a comparison with an earlier value.
pub fn selinux_status_policyload() -> Result<u32> {
    read_status().map(|s| s.policyload)
}

/// `selinux_status_updated()`: tells [`super::access`] what has changed since the last call.
pub(super) fn update() {
    let (seen, last_policyload) = {
        let mut status = lock(&STATUS);
        let Some(status) = &mut *status else {
            return;
        };
        let Ok(seen) = status.read() else {
            return;
        };
        let last = status.last.replace(seen);
        // With netlink, that has been said already.
        if matches!(status.source, Source::Netlink(_))
            || last.is_none_or(|last| last.sequence == seen.sequence)
        {
            return;
        }
        let last_policyload = std::mem::replace(&mut status.last_policyload, seen.policyload);
        (seen, last_policyload)
    };
    set_enforcing(seen.enforcing);
    if seen.policyload != last_policyload {
        policy_was_loaded(seen.policyload);
    }
}
