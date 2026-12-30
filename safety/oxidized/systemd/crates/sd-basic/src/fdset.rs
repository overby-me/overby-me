use crate::async_util::asynchronous_close;
use crate::errno::errno_of;
use crate::fd_util::{close_all_fds, fd_cloexec, fd_dup, fd_get_path};
use crate::log::{LOG_DEBUG, log_enabled};
use crate::parse_util::parse_fd;
use crate::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds};
use crate::{Errno, Result};
use std::collections::BTreeMap;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};

/// Descriptors the set owns, looked up by number, closed when the set goes away.
///
/// Deliberately not `Clone`: duplicating can fail, and the copies have other numbers, while the
/// numbers are what serialized data refers to. See [`FdSet::try_clone`].
#[derive(Debug, Default)]
pub struct FdSet {
    fds: BTreeMap<RawFd, OwnedFd>,
}

fn describe(fd: &OwnedFd) -> String {
    fd_get_path(fd.as_fd()).unwrap_or_else(|_| "n/a".into())
}

impl FdSet {
    pub const fn new() -> Self {
        Self {
            fds: BTreeMap::new(),
        }
    }

    /// Takes over all descriptors of the process above standard error, or only those that have
    /// `O_CLOEXEC` set or unset, and sets `O_CLOEXEC` for them. Nothing else in the process may
    /// own one of these, or it is closed twice.
    pub fn new_fill(filter_cloexec: Option<bool>) -> Result<Self> {
        let mut s = Self::new();
        s.fill(filter_cloexec).inspect_err(|_| s.release())?;
        Ok(s)
    }

    fn fill(&mut self, filter_cloexec: Option<bool>) -> Result {
        // Collected first, so that the descriptor of the directory itself is closed again.
        let names = std::fs::read_dir("/proc/self/fd")
            .and_then(|d| {
                d.map(|de| Ok(de?.file_name()))
                    .collect::<std::io::Result<Vec<_>>>()
            })
            .map_err(|e| {
                if errno_of(&e) == Errno::ENOENT && crate::stat_util::proc_mounted() == Ok(false) {
                    log_debug!("Failed to open /proc/self/fd/, /proc/ is not mounted.");
                    return Errno::ENOSYS;
                }
                log_debug_errno!(e, "Failed to open /proc/self/fd/")
            })?;

        for name in names {
            let fd = parse_fd(&name.to_string_lossy())?;
            if fd < 3 {
                continue;
            }
            // SAFETY: a plain query, fine with descriptors that do not exist.
            let flags = match Errno::result(unsafe { libc::fcntl(fd, libc::F_GETFD) }) {
                Ok(flags) => flags,
                Err(Errno::EBADF) => continue,
                Err(e) => return Err(log_debug_errno!(e, "Failed to get flags of fd={fd}")),
            };
            // What was passed in lacks O_CLOEXEC, what we opened ourselves has it.
            if filter_cloexec.is_some_and(|wanted| (flags & libc::FD_CLOEXEC != 0) != wanted) {
                continue;
            }
            // SAFETY: the caller hands over what matches the filter.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let cloexec = if filter_cloexec == Some(true) {
                Ok(())
            } else {
                fd_cloexec(fd.as_fd(), true)
            };
            let raw = self.put(fd);
            cloexec.map_err(|e| {
                let path = describe(&self.fds[&raw]);
                log_debug_errno!(e, "Failed to set CLOEXEC flag on fd={raw} ({path})")
            })?;
        }
        Ok(())
    }

    /// Forgets the descriptors without closing them.
    fn release(&mut self) {
        while let Some((_, fd)) = self.fds.pop_first() {
            let _ = fd.into_raw_fd();
        }
    }

    /// The descriptors passed in by the service manager; an empty set if there are none.
    pub fn new_listen_fds(unset: bool) -> Result<Self> {
        let mut s = Self::new();
        for fd in SD_LISTEN_FDS_START..SD_LISTEN_FDS_START + sd_listen_fds(unset)? {
            // SAFETY: the protocol gives them to us, and sd_listen_fds() saw that they are open.
            s.put(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        Ok(s)
    }

    /// Returns the number under which the descriptor is found.
    pub fn put(&mut self, fd: OwnedFd) -> RawFd {
        let raw = fd.as_raw_fd();
        self.fds.insert(raw, fd);
        raw
    }

    /// Adds a duplicate and returns its number.
    pub fn put_dup(&mut self, fd: BorrowedFd<'_>) -> Result<RawFd> {
        Ok(self.put(fd_dup(fd)?))
    }

    pub fn contains(&self, fd: RawFd) -> bool {
        self.fds.contains_key(&fd)
    }

    pub fn get(&self, fd: RawFd) -> Option<BorrowedFd<'_>> {
        self.fds.get(&fd).map(AsFd::as_fd)
    }

    /// `ENOENT` if the set does not have it.
    pub fn remove(&mut self, fd: RawFd) -> Result<OwnedFd> {
        self.fds.remove(&fd).ok_or(Errno::ENOENT)
    }

    pub fn steal_first(&mut self) -> Option<OwnedFd> {
        self.fds.pop_first().map(|(_, fd)| fd)
    }

    /// A set of duplicates, with other numbers.
    pub fn try_clone(&self) -> Result<Self> {
        let mut s = Self::new();
        for fd in self.fds.values() {
            s.put_dup(fd.as_fd())?;
        }
        Ok(s)
    }

    pub fn cloexec(&self, b: bool) -> Result {
        self.fds
            .values()
            .try_for_each(|fd| fd_cloexec(fd.as_fd(), b))
    }

    pub fn to_array(&self) -> Vec<RawFd> {
        self.iter().collect()
    }

    /// In ascending order.
    pub fn iter(&self) -> impl Iterator<Item = RawFd> + '_ {
        self.fds.keys().copied()
    }

    /// Closes all descriptors of the process above standard error that are not in the set.
    ///
    /// # Safety
    /// As with [`close_all_fds`].
    pub unsafe fn close_others(&self) -> Result {
        // SAFETY: passed on to the caller.
        unsafe { close_all_fds(&self.to_array()) }
    }

    pub fn len(&self) -> usize {
        self.fds.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fds.is_empty()
    }

    /// Closes and drops all members, optionally without waiting for that.
    pub fn close(&mut self, asynchronous: bool) {
        while let Some(fd) = self.steal_first() {
            // After a reload these include duplicates of the private bus connections and the like.
            if log_enabled(LOG_DEBUG) {
                log_debug!("Closing set fd {} ({})", fd.as_raw_fd(), describe(&fd));
            }
            if asynchronous {
                asynchronous_close(fd);
            }
        }
    }
}

impl FromIterator<OwnedFd> for FdSet {
    fn from_iter<I: IntoIterator<Item = OwnedFd>>(fds: I) -> Self {
        Self {
            fds: fds.into_iter().map(|fd| (fd.as_raw_fd(), fd)).collect(),
        }
    }
}

impl Drop for FdSet {
    fn drop(&mut self) {
        self.close(false);
    }
}

#[cfg(test)]
#[path = "tests/fdset.rs"]
mod tests;
