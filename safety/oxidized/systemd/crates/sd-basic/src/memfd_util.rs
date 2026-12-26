use crate::io_util::pwrite_full;
use crate::{Errno, Result};
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

pub const MFD_ALLOW_SEALING: u32 = libc::MFD_ALLOW_SEALING;
pub const MFD_NOEXEC_SEAL: u32 = libc::MFD_NOEXEC_SEAL;
pub const MFD_EXEC: u32 = libc::MFD_EXEC;

const REQUIRED_SEALS: i32 = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;

pub fn memfd_create_wrapper(name: &str, mode: u32) -> Result<OwnedFd> {
    let name = CString::new(name).map_err(|_e| Errno::EINVAL)?;
    let create = |mode| {
        // SAFETY: the name is NUL terminated and outlives the call.
        let fd = Errno::result(unsafe { libc::memfd_create(name.as_ptr(), mode) })?;
        // SAFETY: the kernel just returned it, nobody else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    };
    match create(mode) {
        // Kernels before 6.3 refuse these two.
        Err(Errno::EINVAL) if mode & (MFD_EXEC | MFD_NOEXEC_SEAL) != 0 => {
            create(mode & !(MFD_EXEC | MFD_NOEXEC_SEAL))
        }
        r => r,
    }
}

/// Without a name it is named after the thread.
pub fn memfd_new_full(name: Option<&str>, extra_flags: u32) -> Result<OwnedFd> {
    let generated;
    let name = match name {
        Some(name) => name,
        None => {
            let comm = crate::process_util::pid_get_comm(0)?;
            generated = if comm.is_empty() {
                "sd".into()
            } else {
                format!("sd-{comm}")
            };
            &generated
        }
    };
    memfd_create_wrapper(name, libc::MFD_CLOEXEC | MFD_NOEXEC_SEAL | extra_flags)
}

pub fn memfd_new(name: Option<&str>) -> Result<OwnedFd> {
    memfd_new_full(name, 0)
}

pub fn memfd_new_and_seal(name: Option<&str>, data: &[u8]) -> Result<OwnedFd> {
    let fd = memfd_new_full(name, MFD_ALLOW_SEALING)?;
    if !data.is_empty() {
        pwrite_full(fd.as_fd(), data, 0)?;
    }
    memfd_set_sealed(fd.as_fd())?;
    Ok(fd)
}

pub fn memfd_new_and_seal_string(name: Option<&str>, s: &str) -> Result<OwnedFd> {
    memfd_new_and_seal(name, s.as_bytes())
}

pub fn memfd_set_sealed(fd: BorrowedFd<'_>) -> Result {
    // SAFETY: plain system call.
    Errno::result(unsafe {
        libc::fcntl(
            fd.as_raw_fd(),
            libc::F_ADD_SEALS,
            libc::F_SEAL_SEAL | REQUIRED_SEALS,
        )
    })
    .map(drop)
}

/// `F_SEAL_EXEC` is not looked at, older kernels do not have it.
pub fn memfd_get_sealed(fd: BorrowedFd<'_>) -> Result<bool> {
    // SAFETY: plain system call.
    let seals = Errno::result(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) })?;
    Ok(seals & REQUIRED_SEALS == REQUIRED_SEALS)
}

/// Fine with one that is sealed already.
pub fn memfd_set_sealed_gracefully(fd: BorrowedFd<'_>) -> Result {
    match memfd_set_sealed(fd) {
        Err(Errno::EPERM) if memfd_get_sealed(fd)? => Ok(()),
        r => r,
    }
}

pub fn memfd_get_size(fd: BorrowedFd<'_>) -> Result<u64> {
    Ok(nix::sys::stat::fstat(fd)?.st_size as u64)
}

pub fn memfd_set_size(fd: BorrowedFd<'_>, size: u64) -> Result {
    nix::unistd::ftruncate(fd, size as i64)
}

#[cfg(test)]
#[path = "tests/memfd_util.rs"]
mod tests;
