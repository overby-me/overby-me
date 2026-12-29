//! With `AT_SYMLINK_FOLLOW` a symlink is followed, by default it is not. An empty path means the
//! descriptor itself, or the working directory for `AT_FDCWD`.

use crate::fd_util::{fd_is_opath, format_proc_fd_path, is_fdcwd, resolve_xat_fdroot};
use crate::fs_util::at_flags_normalize_nofollow;
use crate::nulstr_util::{strv_make_nulstr, strv_parse_nulstr};
use crate::parse_util::parse_boolean;
use crate::stat_util::{StatxRequest, statx_timestamp_load, xstatx_full};
use crate::time::{USEC_INFINITY, Usec, now, timestamp_is_set};
use crate::{Errno, Result};
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;
use std::ffi::{CString, c_void};
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

/// The system calls with descriptor and path exist since kernel 6.13.
static HAVE_XATTRAT: AtomicBool = AtomicBool::new(true);

fn cstring(s: impl AsRef<[u8]>) -> Result<CString> {
    CString::new(s.as_ref()).map_err(|_e| Errno::EINVAL)
}

/// What the classic system calls can work on.
enum Target<'a> {
    Path(CString, bool),
    Fd(BorrowedFd<'a>),
    /// `O_PATH` descriptors are only good for their path in /proc/.
    Opath(CString, #[allow(dead_code)] Option<OwnedFd>),
}

fn pin_inode<'a>(fd: BorrowedFd<'a>, path: &str, at_flags: i32) -> Result<Target<'a>> {
    let follow = at_flags & libc::AT_SYMLINK_FOLLOW != 0;
    let (fd, path) = resolve_xat_fdroot(fd, path);
    if is_fdcwd(fd) {
        return Ok(Target::Path(
            cstring(if path.is_empty() { "." } else { path.as_str() })?,
            follow,
        ));
    }
    if path.is_empty() {
        return if fd_is_opath(fd)? {
            Ok(Target::Opath(cstring(format_proc_fd_path(fd))?, None))
        } else {
            Ok(Target::Fd(fd))
        };
    }
    let mut flags = OFlag::O_PATH | OFlag::O_CLOEXEC;
    flags.set(OFlag::O_NOFOLLOW, !follow);
    let tfd = openat(fd, path.as_str(), flags, Mode::empty())?;
    let proc_path = cstring(format_proc_fd_path(std::os::fd::AsFd::as_fd(&tfd)))?;
    Ok(Target::Opath(proc_path, Some(tfd)))
}

/// Calls again with the size the kernel asks for until it fits, giving up with `EBUSY` if somebody
/// keeps changing it. `read` gets a buffer and its size, or NULL and 0.
fn read_growing(mut read: impl FnMut(*mut c_void, usize) -> isize) -> Result<Vec<u8>> {
    let mut l = 100;
    for _ in 0..7 {
        let mut v = vec![0u8; l];
        match Errno::result(read(v.as_mut_ptr().cast(), l)) {
            Ok(n) => {
                v.truncate(n as usize);
                return Ok(v);
            }
            Err(Errno::ERANGE) => {}
            Err(e) => return Err(e),
        }
        l = Errno::result(read(std::ptr::null_mut(), 0))? as usize;
    }
    Err(Errno::EBUSY)
}

pub fn getxattr_at_malloc(
    fd: BorrowedFd,
    path: &str,
    name: impl AsRef<[u8]>,
    at_flags: i32,
) -> Result<Vec<u8>> {
    let target = pin_inode(fd, path, at_flags)?;
    let name = cstring(name)?;
    let name = name.as_ptr();
    read_growing(|buf, size| match &target {
        // SAFETY: the strings are terminated, and the buffer has this size, see read_growing().
        Target::Path(p, true) | Target::Opath(p, _) => unsafe {
            libc::getxattr(p.as_ptr(), name, buf, size)
        },
        // SAFETY: as above.
        Target::Path(p, false) => unsafe { libc::lgetxattr(p.as_ptr(), name, buf, size) },
        // SAFETY: as above.
        Target::Fd(fd) => unsafe { libc::fgetxattr(fd.as_raw_fd(), name, buf, size) },
    })
}

/// As text. A NUL byte at the end is dropped, others are `EBADMSG`.
pub fn getxattr_at_string(fd: BorrowedFd, path: &str, name: &str, at_flags: i32) -> Result<String> {
    let mut v = getxattr_at_malloc(fd, path, name, at_flags)?;
    if v.last() == Some(&0) {
        v.pop();
    }
    if v.contains(&0) {
        return Err(Errno::EBADMSG);
    }
    Ok(crate::utf8::into_string(v))
}

pub fn getxattr_malloc(path: &str, name: &str) -> Result<Vec<u8>> {
    getxattr_at_malloc(
        crate::fd_util::AT_FDCWD,
        path,
        name,
        libc::AT_SYMLINK_FOLLOW,
    )
}

pub fn lgetxattr_malloc(path: &str, name: &str) -> Result<Vec<u8>> {
    getxattr_at_malloc(crate::fd_util::AT_FDCWD, path, name, 0)
}

pub fn fgetxattr_malloc(fd: BorrowedFd, name: impl AsRef<[u8]>) -> Result<Vec<u8>> {
    getxattr_at_malloc(fd, "", name, libc::AT_EMPTY_PATH)
}

pub fn getxattr_at_bool(fd: BorrowedFd, path: &str, name: &str, at_flags: i32) -> Result<bool> {
    parse_boolean(&getxattr_at_string(fd, path, name, at_flags)?)
}

/// A list of NUL-terminated strings.
pub fn getxattr_at_strv(
    fd: BorrowedFd,
    path: &str,
    name: &str,
    at_flags: i32,
) -> Result<Vec<String>> {
    let v = getxattr_at_malloc(fd, path, name, at_flags)?;
    Ok(strv_parse_nulstr(&v)
        .into_iter()
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect())
}

/// The names of all extended attributes, which need not be UTF-8.
pub fn listxattr_at_bytes(fd: BorrowedFd, path: &str, at_flags: i32) -> Result<Vec<Vec<u8>>> {
    let target = pin_inode(fd, path, at_flags)?;
    let v = read_growing(|buf, size| match &target {
        // SAFETY: the path is terminated, and the buffer has this size, see read_growing().
        Target::Path(p, true) | Target::Opath(p, _) => unsafe {
            libc::listxattr(p.as_ptr(), buf.cast(), size)
        },
        // SAFETY: as above.
        Target::Path(p, false) => unsafe { libc::llistxattr(p.as_ptr(), buf.cast(), size) },
        // SAFETY: as above.
        Target::Fd(fd) => unsafe { libc::flistxattr(fd.as_raw_fd(), buf.cast(), size) },
    })?;
    Ok(strv_parse_nulstr(&v)
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect())
}

/// The same as text.
pub fn listxattr_at_malloc(fd: BorrowedFd, path: &str, at_flags: i32) -> Result<Vec<String>> {
    let names = listxattr_at_bytes(fd, path, at_flags)?;
    Ok(names.into_iter().map(crate::utf8::into_string).collect())
}

pub fn listxattr_malloc(path: &str) -> Result<Vec<String>> {
    listxattr_at_malloc(crate::fd_util::AT_FDCWD, path, libc::AT_SYMLINK_FOLLOW)
}

pub fn flistxattr_malloc(fd: BorrowedFd) -> Result<Vec<String>> {
    listxattr_at_malloc(fd, "", libc::AT_EMPTY_PATH)
}

/// Runs one of the newer system calls. `None` if the kernel lacks them.
fn try_xattrat(call: impl FnOnce() -> libc::c_long) -> Option<Result> {
    if !HAVE_XATTRAT.load(Ordering::Relaxed) {
        return None;
    }
    match Errno::result(call()) {
        // Not EOPNOTSUPP, which is about the file system.
        Err(Errno::ENOSYS) => {
            HAVE_XATTRAT.store(false, Ordering::Relaxed);
            None
        }
        r => Some(r.map(drop)),
    }
}

/// Without `xattr_flags` nothing is written if the value is the same already, so that timestamps
/// stay as they are.
pub fn xsetxattr_full(
    fd: BorrowedFd,
    path: &str,
    at_flags: i32,
    name: impl AsRef<[u8]>,
    value: &[u8],
    xattr_flags: i32,
) -> Result {
    let name = name.as_ref();
    if xattr_flags == 0
        && getxattr_at_malloc(fd, path, name, at_flags).is_ok_and(|old| old == value)
    {
        return Ok(());
    }
    let cname = cstring(name)?;
    if !path.is_empty() {
        #[repr(C, align(8))]
        struct XattrArgs {
            value: u64,
            size: u32,
            flags: u32,
        }
        let args = XattrArgs {
            value: value.as_ptr() as u64,
            size: value.len() as u32,
            flags: xattr_flags as u32,
        };
        let (dir_fd, path) = resolve_xat_fdroot(fd, path);
        let cpath = cstring(&path)?;
        // SAFETY: the strings and the structure outlive the call.
        let r = try_xattrat(|| unsafe {
            libc::syscall(
                SYS_SETXATTRAT,
                dir_fd.as_raw_fd(),
                cpath.as_ptr(),
                at_flags_normalize_nofollow(at_flags),
                cname.as_ptr(),
                &raw const args,
                size_of::<XattrArgs>(),
            )
        });
        if let Some(r) = r {
            return r;
        }
    }
    let (name, p, l) = (cname.as_ptr(), value.as_ptr().cast(), value.len());
    let target = pin_inode(fd, path, at_flags)?;
    let r = match &target {
        // SAFETY: the strings are terminated, and the value has this length.
        Target::Path(t, true) | Target::Opath(t, _) => unsafe {
            libc::setxattr(t.as_ptr(), name, p, l, xattr_flags)
        },
        // SAFETY: as above.
        Target::Path(t, false) => unsafe { libc::lsetxattr(t.as_ptr(), name, p, l, xattr_flags) },
        // SAFETY: as above.
        Target::Fd(fd) => unsafe { libc::fsetxattr(fd.as_raw_fd(), name, p, l, xattr_flags) },
    };
    Errno::result(r).map(drop)
}

pub fn xsetxattr(fd: BorrowedFd, path: &str, at_flags: i32, name: &str, value: &str) -> Result {
    xsetxattr_full(fd, path, at_flags, name, value.as_bytes(), 0)
}

pub fn xsetxattr_strv<T: AsRef<[u8]>>(
    fd: BorrowedFd,
    path: &str,
    at_flags: i32,
    name: &str,
    l: &[T],
) -> Result {
    xsetxattr_full(fd, path, at_flags, name, &strv_make_nulstr(l), 0)
}

pub fn xremovexattr(fd: BorrowedFd, path: &str, at_flags: i32, name: &str) -> Result {
    let cname = cstring(name)?;
    if !path.is_empty() {
        let (dir_fd, path) = resolve_xat_fdroot(fd, path);
        let cpath = cstring(&path)?;
        // SAFETY: the strings outlive the call.
        let r = try_xattrat(|| unsafe {
            libc::syscall(
                SYS_REMOVEXATTRAT,
                dir_fd.as_raw_fd(),
                cpath.as_ptr(),
                at_flags_normalize_nofollow(at_flags),
                cname.as_ptr(),
            )
        });
        if let Some(r) = r {
            return r;
        }
    }
    let name = cname.as_ptr();
    let target = pin_inode(fd, path, at_flags)?;
    let r = match &target {
        // SAFETY: both strings are terminated.
        Target::Path(t, true) | Target::Opath(t, _) => unsafe {
            libc::removexattr(t.as_ptr(), name)
        },
        // SAFETY: as above.
        Target::Path(t, false) => unsafe { libc::lremovexattr(t.as_ptr(), name) },
        // SAFETY: as above.
        Target::Fd(fd) => unsafe { libc::fremovexattr(fd.as_raw_fd(), name) },
    };
    Errno::result(r).map(drop)
}

/// The same numbers on all architectures, except for an offset on alpha.
const SYS_SETXATTRAT: libc::c_long = 463;
const SYS_REMOVEXATTRAT: libc::c_long = 466;

/// The older of what the file system and the attribute `user.crtime_usec` say.
pub fn getcrtime_at(fd: BorrowedFd, path: &str, at_flags: i32) -> Result<Usec> {
    let request = StatxRequest {
        optional_mask: libc::STATX_BTIME,
        ..Default::default()
    };
    let a = match xstatx_full(
        fd,
        path,
        at_flags_normalize_nofollow(at_flags) | libc::AT_STATX_DONT_SYNC,
        request,
    ) {
        Ok((sx, true)) if sx.stx_btime.tv_sec != 0 => statx_timestamp_load(&sx.stx_btime),
        _ => USEC_INFINITY,
    };
    let b = getxattr_at_malloc(fd, path, "user.crtime_usec", at_flags).and_then(|le| {
        let u = u64::from_le_bytes(le.try_into().map_err(|_le| Errno::EIO)?);
        if timestamp_is_set(u) {
            Ok(u)
        } else {
            Err(Errno::EIO)
        }
    });
    match b {
        Ok(b) => Ok(a.min(b)),
        Err(_) if a != USEC_INFINITY => Ok(a),
        Err(e) => Err(e),
    }
}

pub fn fd_getcrtime(fd: BorrowedFd) -> Result<Usec> {
    getcrtime_at(fd, "", 0)
}

/// Uses the current time if `usec` is not a point in time.
pub fn fd_setcrtime(fd: BorrowedFd, usec: Usec) -> Result {
    let usec = if timestamp_is_set(usec) {
        usec
    } else {
        now(libc::CLOCK_REALTIME)
    };
    xsetxattr_full(
        fd,
        "",
        libc::AT_EMPTY_PATH,
        "user.crtime_usec",
        &usec.to_le_bytes(),
        0,
    )
}

pub fn xattr_is_acl(name: impl AsRef<[u8]>) -> bool {
    matches!(
        name.as_ref(),
        b"system.posix_acl_access" | b"system.posix_acl_default"
    )
}

pub fn xattr_is_selinux(name: impl AsRef<[u8]>) -> bool {
    name.as_ref() == b"security.selinux"
}

#[cfg(test)]
#[path = "tests/xattr_util.rs"]
mod tests;
