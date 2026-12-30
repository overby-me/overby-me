//! Locks around everything that reads or writes metadata, after libcryptsetup's `docs/LUKS2-locking.txt`. They are the same ones, so
//! that programs with either implementation can work on the same disk at the same time.

use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{FileStat, Mode, fstat, major, minor, mkdirat};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error};

use sd_crypt::device::Device;

const LOCK_DIR: (&str, &str) = ("/run", "cryptsetup");

fn flock(fd: &OwnedFd, operation: libc::c_int) -> Result {
    loop {
        // SAFETY: only integers are passed.
        match Errno::result(unsafe { libc::flock(fd.as_raw_fd(), operation) }) {
            Err(Errno::EINTR) => {}
            r => return r.map(drop),
        }
    }
}

/// A lock on the metadata of a device, or on something that has a name.
pub struct Lock {
    file: OwnedFd,
    /// The file is there only for this, and goes away with the last one who has it locked.
    resource: Option<Resource>,
}

struct Resource {
    directory: OwnedFd,
    name: String,
}

impl Resource {
    /// Whether the name still stands for this file. The last user may have removed it while we were waiting.
    fn is(&self, file: &OwnedFd) -> bool {
        let same = |a: FileStat, b: FileStat| a.st_dev == b.st_dev && a.st_ino == b.st_ino;
        let flags = nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW;
        let there = nix::sys::stat::fstatat(&self.directory, self.name.as_str(), flags);
        there.is_ok_and(|a| fstat(file).is_ok_and(|b| same(a, b)))
    }
}

fn open_directory() -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let (parent, name) = LOCK_DIR;
    let parent = open(parent, flags, Mode::empty())?;
    let directory = || openat(&parent, name, flags | OFlag::O_NOFOLLOW, Mode::empty());
    match directory() {
        Err(Errno::ENOENT) => {
            log_debug!("Creating the directory for locks.");
            match mkdirat(&parent, name, Mode::S_IRWXU) {
                Ok(()) | Err(Errno::EEXIST) => directory(),
                Err(e) => Err(e),
            }
        }
        r => r,
    }
}

impl Lock {
    /// A lock that is not about one device. The name is that of a file in the directory for locks.
    pub fn named(name: &str, exclusive: bool, wait: bool) -> Result<Self> {
        let operation = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        } | if wait { 0 } else { libc::LOCK_NB };
        let resource = Resource {
            directory: open_directory()?,
            name: name.to_owned(),
        };
        loop {
            let flags = OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
            let mode = Mode::from_bits_truncate(0o644);
            let file = openat(&resource.directory, name, flags, mode)?;
            flock(&file, operation)?;
            if resource.is(&file) {
                return Ok(Self {
                    file,
                    resource: Some(resource),
                });
            }
        }
    }

    fn device(device: &Device, exclusive: bool) -> Result<Self> {
        if let Ok(d) = device.devnum() {
            return Self::named(&format!("L_{}:{}", major(d), minor(d)), exclusive, true);
        }
        // Everybody who may use a file can lock it.
        let file = device
            .open(OFlag::O_RDWR | OFlag::O_NONBLOCK)
            .or_else(|_e| device.open(OFlag::O_RDONLY | OFlag::O_NONBLOCK))?;
        flock(
            &file,
            if exclusive {
                libc::LOCK_EX
            } else {
                libc::LOCK_SH
            },
        )?;
        Ok(Self {
            file,
            resource: None,
        })
    }

    pub fn read(device: &Device) -> Result<Self> {
        Self::device(device, false).map_err(|e| {
            log_error!("Could not lock {} for reading.", device.path());
            log_debug_errno!(e, "Failed to lock");
            Errno::EINVAL
        })
    }

    pub fn write(device: &Device) -> Result<Self> {
        Self::device(device, true).map_err(|e| {
            log_error!("Could not lock {} for writing.", device.path());
            log_debug_errno!(e, "Failed to lock");
            Errno::EINVAL
        })
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = flock(&self.file, libc::LOCK_UN);
        // Whoever is alone with the file removes it. If somebody else has it by then, it is theirs.
        if let Some(resource) = &self.resource
            && flock(&self.file, libc::LOCK_EX | libc::LOCK_NB).is_ok()
            && resource.is(&self.file)
        {
            let flags = nix::unistd::UnlinkatFlags::NoRemoveDir;
            let _ =
                nix::unistd::unlinkat(resource.directory.as_fd(), resource.name.as_str(), flags);
        }
    }
}

#[cfg(test)]
#[path = "tests/lock.rs"]
mod tests;
