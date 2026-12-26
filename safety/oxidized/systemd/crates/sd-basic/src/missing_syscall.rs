//! System calls that neither the libc nor the nix crate wrap.

use crate::{Errno, Result};
use nix::NixPath;
use nix::fcntl::OFlag;
use std::ffi::{CStr, c_int, c_uint};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

/// Newer than what our libc crate knows, and the same on all architectures but alpha.
const SYS_OPEN_TREE_ATTR: libc::c_long = 467;

pub const FSOPEN_CLOEXEC: c_uint = 1;
pub const FSMOUNT_CLOEXEC: c_uint = 1;

pub const FSCONFIG_SET_FLAG: c_uint = 0;
pub const FSCONFIG_SET_STRING: c_uint = 1;
pub const FSCONFIG_SET_FD: c_uint = 5;
pub const FSCONFIG_CMD_CREATE: c_uint = 6;
pub const FSCONFIG_CMD_RECONFIGURE: c_uint = 7;

pub const MOVE_MOUNT_F_EMPTY_PATH: c_uint = 0x04;
pub const MOVE_MOUNT_T_EMPTY_PATH: c_uint = 0x40;
pub const MOVE_MOUNT_BENEATH: c_uint = 0x200;

pub const OPEN_TREE_CLONE: c_uint = 1;
pub const OPEN_TREE_CLOEXEC: c_uint = libc::O_CLOEXEC as c_uint;

pub const MOUNT_ATTR_RDONLY: u64 = 0x01;
pub const MOUNT_ATTR_NOSUID: u64 = 0x02;
pub const MOUNT_ATTR_NODEV: u64 = 0x04;
pub const MOUNT_ATTR_NOEXEC: u64 = 0x08;
pub const MOUNT_ATTR_ATIME: u64 = 0x70;
pub const MOUNT_ATTR_RELATIME: u64 = 0;
pub const MOUNT_ATTR_NOATIME: u64 = 0x10;
pub const MOUNT_ATTR_STRICTATIME: u64 = 0x20;
pub const MOUNT_ATTR_NODIRATIME: u64 = 0x80;
pub const MOUNT_ATTR_IDMAP: u64 = 0x0010_0000;
pub const MOUNT_ATTR_NOSYMFOLLOW: u64 = 0x0020_0000;

pub const RESOLVE_NO_XDEV: u64 = 0x01;
pub const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
pub const RESOLVE_NO_SYMLINKS: u64 = 0x04;
pub const RESOLVE_BENEATH: u64 = 0x08;
pub const RESOLVE_IN_ROOT: u64 = 0x10;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MountAttr {
    pub attr_set: u64,
    pub attr_clr: u64,
    pub propagation: u64,
    pub userns_fd: u64,
}

/// The descriptor a system call returned.
///
/// # Safety
/// `r` must be the result of a system call that returns a new descriptor.
unsafe fn owned(r: libc::c_long) -> Result<OwnedFd> {
    let fd = Errno::result(r)? as RawFd;
    // SAFETY: new, so nobody else owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn openat2(dir_fd: BorrowedFd, path: &str, flags: OFlag, resolve: u64) -> Result<OwnedFd> {
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let how = OpenHow {
        flags: flags.bits() as u64,
        mode: 0,
        resolve,
    };
    path.with_nix_path(|p| {
        // SAFETY: path and structure outlive the call, and the size is the structure's.
        let r = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dir_fd.as_raw_fd(),
                p.as_ptr(),
                &raw const how,
                size_of_val(&how),
            )
        };
        // SAFETY: openat2() opens a new descriptor.
        unsafe { owned(r) }
    })?
}

pub fn open_tree(dir_fd: BorrowedFd, path: &str, flags: c_uint) -> Result<OwnedFd> {
    path.with_nix_path(|p| {
        // SAFETY: the path outlives the call.
        let r =
            unsafe { libc::syscall(libc::SYS_open_tree, dir_fd.as_raw_fd(), p.as_ptr(), flags) };
        // SAFETY: open_tree() opens a new descriptor.
        unsafe { owned(r) }
    })?
}

pub fn move_mount(
    from: BorrowedFd,
    from_path: &str,
    to: BorrowedFd,
    to_path: &str,
    flags: c_uint,
) -> Result {
    let r = from_path.with_nix_path(|f| {
        to_path.with_nix_path(|t| {
            // SAFETY: the paths outlive the call.
            unsafe {
                libc::syscall(
                    libc::SYS_move_mount,
                    from.as_raw_fd(),
                    f.as_ptr(),
                    to.as_raw_fd(),
                    t.as_ptr(),
                    flags,
                )
            }
        })
    })??;
    Errno::result(r).map(drop)
}

pub fn fsopen(fstype: &str, flags: c_uint) -> Result<OwnedFd> {
    fstype.with_nix_path(|p| {
        // SAFETY: the string outlives the call.
        let r = unsafe { libc::syscall(libc::SYS_fsopen, p.as_ptr(), flags) };
        // SAFETY: fsopen() opens a new descriptor.
        unsafe { owned(r) }
    })?
}

fn fsconfig(
    fd: BorrowedFd,
    cmd: c_uint,
    key: Option<&CStr>,
    value: Option<&CStr>,
    aux: c_int,
) -> Result {
    let pointer = |s: Option<&CStr>| s.map_or(std::ptr::null(), CStr::as_ptr);
    // SAFETY: both strings outlive the call, and are optional.
    let r = unsafe {
        libc::syscall(
            libc::SYS_fsconfig,
            fd.as_raw_fd(),
            cmd,
            pointer(key),
            pointer(value),
            aux,
        )
    };
    Errno::result(r).map(drop)
}

/// Sets a string option, or a flag if there is no value.
pub fn fsconfig_set(fd: BorrowedFd, key: &str, value: Option<&str>) -> Result {
    key.with_nix_path(|key| match value {
        Some(value) => {
            value.with_nix_path(|v| fsconfig(fd, FSCONFIG_SET_STRING, Some(key), Some(v), 0))?
        }
        None => fsconfig(fd, FSCONFIG_SET_FLAG, Some(key), None, 0),
    })?
}

pub fn fsconfig_set_fd(fd: BorrowedFd, key: &str, value: BorrowedFd) -> Result {
    key.with_nix_path(|key| fsconfig(fd, FSCONFIG_SET_FD, Some(key), None, value.as_raw_fd()))?
}

/// `FSCONFIG_CMD_CREATE` or `FSCONFIG_CMD_RECONFIGURE`.
pub fn fsconfig_cmd(fd: BorrowedFd, cmd: c_uint) -> Result {
    fsconfig(fd, cmd, None, None, 0)
}

pub fn fsmount(fd: BorrowedFd, flags: c_uint, mount_attrs: u64) -> Result<OwnedFd> {
    // SAFETY: takes no pointers.
    let r = unsafe {
        libc::syscall(
            libc::SYS_fsmount,
            fd.as_raw_fd(),
            flags,
            mount_attrs as c_uint,
        )
    };
    // SAFETY: fsmount() opens a new descriptor.
    unsafe { owned(r) }
}

pub fn mount_setattr(dir_fd: BorrowedFd, path: &str, flags: c_uint, attr: &MountAttr) -> Result {
    let r = path.with_nix_path(|p| {
        // SAFETY: path and structure outlive the call, and the size is the structure's.
        unsafe {
            libc::syscall(
                libc::SYS_mount_setattr,
                dir_fd.as_raw_fd(),
                p.as_ptr(),
                flags,
                std::ptr::from_ref(attr),
                size_of_val(attr),
            )
        }
    })?;
    Errno::result(r).map(drop)
}

pub fn open_tree_attr(
    dir_fd: BorrowedFd,
    path: &str,
    flags: c_uint,
    attr: &MountAttr,
) -> Result<OwnedFd> {
    path.with_nix_path(|p| {
        // SAFETY: path and structure outlive the call, and the size is the structure's.
        let r = unsafe {
            libc::syscall(
                SYS_OPEN_TREE_ATTR,
                dir_fd.as_raw_fd(),
                p.as_ptr(),
                flags,
                std::ptr::from_ref(attr),
                size_of_val(attr),
            )
        };
        // SAFETY: open_tree_attr() opens a new descriptor.
        unsafe { owned(r) }
    })?
}

pub fn fchmodat2(dir_fd: BorrowedFd, path: &str, mode: libc::mode_t, flags: c_int) -> Result {
    let r = path.with_nix_path(|p| {
        // SAFETY: the path outlives the call.
        unsafe {
            libc::syscall(
                libc::SYS_fchmodat2,
                dir_fd.as_raw_fd(),
                p.as_ptr(),
                mode,
                flags,
            )
        }
    })?;
    Errno::result(r).map(drop)
}
