//! `sd-daemon.h`

use std::ffi::{CStr, VaList, c_char, c_int, c_uint};
use std::mem::{MaybeUninit, offset_of};
use std::os::fd::BorrowedFd;
use std::slice;

use nix::sys::stat::{FileStat, fstat, stat};
use sd_basic::env_util::set_unset_env;
use sd_basic::fd_util::{borrow_fd, fd_validate};
use sd_basic::filesystems::PID_FS_MAGIC;
use sd_basic::path_util::path_is_absolute;
use sd_basic::pidfd_util::{pidfd_check_pidfs, pidfd_get_inode_id};
use sd_basic::sd_daemon as daemon;
use sd_basic::stat_util::{fd_is_fs_type, stat_inode_same};
use sd_basic::{Errno, Result};

use crate::ffi::{Formatted, IntoC, assert_return, neg, opt_str, put, strv};

#[unsafe(no_mangle)]
pub extern "C" fn sd_booted() -> c_int {
    daemon::sd_booted().into_c()
}

#[unsafe(no_mangle)]
pub extern "C" fn sd_listen_fds(unset_environment: c_int) -> c_int {
    daemon::sd_listen_fds(unset_environment != 0).into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_listen_fds_with_names(
    unset_environment: c_int,
    ret_names: *mut *mut *mut c_char,
) -> c_int {
    if ret_names.is_null() {
        return sd_listen_fds(unset_environment);
    }
    daemon::sd_listen_fds_with_names(unset_environment != 0)
        .and_then(|names| {
            // Without descriptors C leaves the caller's variable alone.
            if !names.is_empty() {
                // SAFETY: a place for the result.
                unsafe { ret_names.write(strv(&names)?) };
            }
            Ok(names.len() as c_int)
        })
        .into_c()
}

/// What `path` is, `None` if there is nothing.
///
/// # Safety
///
/// `path` is a C string.
unsafe fn stat_path(path: *const c_char) -> Result<Option<FileStat>> {
    // SAFETY: see above.
    match stat(unsafe { CStr::from_ptr(path) }) {
        Ok(st) => Ok(Some(st)),
        Err(Errno::ENOENT | Errno::ENOTDIR) => Ok(None),
        Err(e) => Err(e),
    }
}

const fn format(st: &FileStat) -> libc::mode_t {
    st.st_mode & libc::S_IFMT
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_is_fifo(fd: c_int, path: *const c_char) -> c_int {
    assert_return!(fd >= 0, neg(Errno::EBADF));
    (|| {
        // SAFETY: only used for this call.
        let st = fstat(unsafe { borrow_fd(fd) })?;
        if format(&st) != libc::S_IFIFO || path.is_null() {
            return Ok(format(&st) == libc::S_IFIFO);
        }
        // SAFETY: a C string.
        Ok(unsafe { stat_path(path) }?.is_some_and(|other| stat_inode_same(&other, &st)))
    })()
    .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_is_special(fd: c_int, path: *const c_char) -> c_int {
    assert_return!(fd >= 0, neg(Errno::EBADF));
    (|| {
        // SAFETY: only used for this call.
        let st = fstat(unsafe { borrow_fd(fd) })?;
        let special = matches!(format(&st), libc::S_IFREG | libc::S_IFCHR);
        if !special || path.is_null() {
            return Ok(special);
        }
        // SAFETY: a C string.
        Ok(unsafe { stat_path(path) }?.is_some_and(|other| {
            format(&other) == format(&st)
                && if format(&st) == libc::S_IFREG {
                    stat_inode_same(&other, &st)
                } else {
                    other.st_rdev == st.st_rdev
                }
        }))
    })()
    .into_c()
}

/// Negative is "whatever".
fn listening(l: c_int) -> Option<bool> {
    (l >= 0).then_some(l != 0)
}

/// Whether it is a socket of that kind, no matter which family.
fn is_socket(fd: BorrowedFd<'_>, type_: c_int, l: c_int) -> Result<bool> {
    assert_return!(type_ >= 0, Err(Errno::EINVAL));
    daemon::sd_is_socket(fd, 0, type_, listening(l))
}

#[unsafe(no_mangle)]
pub extern "C" fn sd_is_socket(fd: c_int, family: c_int, type_: c_int, l: c_int) -> c_int {
    assert_return!(fd >= 0, neg(Errno::EBADF));
    assert_return!(family >= 0, neg(Errno::EINVAL));
    assert_return!(type_ >= 0, neg(Errno::EINVAL));
    // SAFETY: only used for this call.
    daemon::sd_is_socket(unsafe { borrow_fd(fd) }, family, type_, listening(l)).into_c()
}

/// The address of a socket as the kernel writes it, and its length.
fn raw_sockname(fd: BorrowedFd<'_>) -> Result<(libc::sockaddr_storage, usize)> {
    use std::os::fd::AsRawFd;
    let mut address = MaybeUninit::<libc::sockaddr_storage>::zeroed();
    let mut l = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    // SAFETY: the length is that of the buffer. Zeros are a valid address for all that the kernel does not write.
    let address = unsafe {
        Errno::result(libc::getsockname(
            fd.as_raw_fd(),
            address.as_mut_ptr().cast(),
            &raw mut l,
        ))?;
        address.assume_init()
    };
    if (l as usize) < size_of::<libc::sa_family_t>() {
        return Err(Errno::EINVAL);
    }
    Ok((address, l as usize))
}

/// The port is in the same place for both families.
fn port_of(address: &libc::sockaddr_storage) -> u16 {
    const {
        assert!(
            offset_of!(libc::sockaddr_in, sin_port) == offset_of!(libc::sockaddr_in6, sin6_port),
            "the port is somewhere else in one of them"
        );
    }
    // SAFETY: the storage is large enough for a sockaddr_in, and aligned for it.
    u16::from_be(unsafe { (*(&raw const *address).cast::<libc::sockaddr_in>()).sin_port })
}

fn is_inet(family: c_int) -> bool {
    matches!(family, libc::AF_INET | libc::AF_INET6)
}

#[unsafe(no_mangle)]
pub extern "C" fn sd_is_socket_inet(
    fd: c_int,
    family: c_int,
    type_: c_int,
    l: c_int,
    port: u16,
) -> c_int {
    assert_return!(fd >= 0, neg(Errno::EBADF));
    assert_return!(family == 0 || is_inet(family), neg(Errno::EINVAL));
    (|| {
        // SAFETY: only used for this call.
        let fd = unsafe { borrow_fd(fd) };
        if !is_socket(fd, type_, l)? {
            return Ok(false);
        }
        let (address, _) = raw_sockname(fd)?;
        let own = c_int::from(address.ss_family);
        Ok(is_inet(own)
            && (family == 0 || own == family)
            && (port == 0 || port == port_of(&address)))
    })()
    .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_is_socket_sockaddr(
    fd: c_int,
    type_: c_int,
    addr: *const libc::sockaddr,
    addr_len: c_uint,
    l: c_int,
) -> c_int {
    assert_return!(fd >= 0, neg(Errno::EBADF));
    assert_return!(!addr.is_null(), neg(Errno::EINVAL));
    let addr_len = addr_len as usize;
    assert_return!(
        addr_len >= size_of::<libc::sa_family_t>(),
        neg(Errno::ENOBUFS)
    );
    // SAFETY: as long as the caller says. It may come out of a buffer of bytes, so nothing is known about its alignment.
    let family = c_int::from(unsafe { (&raw const (*addr).sa_family).read_unaligned() });
    assert_return!(is_inet(family), neg(Errno::EPFNOSUPPORT));

    (|| {
        // SAFETY: only used for this call.
        let fd = unsafe { borrow_fd(fd) };
        if !is_socket(fd, type_, l)? {
            return Ok(false);
        }
        let (own, own_len) = raw_sockname(fd)?;
        if c_int::from(own.ss_family) != family {
            return Ok(false);
        }
        let too_short = |size| own_len < size || addr_len < size;
        if family == libc::AF_INET {
            if too_short(size_of::<libc::sockaddr_in>()) {
                return Err(Errno::EINVAL);
            }
            // SAFETY: both are as long as that, and storage is aligned for every address.
            let (own, want) = unsafe {
                (
                    (&raw const own).cast::<libc::sockaddr_in>().read(),
                    addr.cast::<libc::sockaddr_in>().read_unaligned(),
                )
            };
            Ok((want.sin_port == 0 || want.sin_port == own.sin_port)
                && want.sin_addr.s_addr == own.sin_addr.s_addr)
        } else {
            if too_short(size_of::<libc::sockaddr_in6>()) {
                return Err(Errno::EINVAL);
            }
            // SAFETY: likewise.
            let (own, want) = unsafe {
                (
                    (&raw const own).cast::<libc::sockaddr_in6>().read(),
                    addr.cast::<libc::sockaddr_in6>().read_unaligned(),
                )
            };
            let any_or = |want: u32, own: u32| want == 0 || want == own;
            Ok((want.sin6_port == 0 || want.sin6_port == own.sin6_port)
                && any_or(want.sin6_flowinfo, own.sin6_flowinfo)
                && any_or(want.sin6_scope_id, own.sin6_scope_id)
                && want.sin6_addr.s6_addr == own.sin6_addr.s6_addr)
        }
    })()
    .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_is_socket_unix(
    fd: c_int,
    type_: c_int,
    l: c_int,
    path: *const c_char,
    length: usize,
) -> c_int {
    assert_return!(fd >= 0, neg(Errno::EBADF));
    assert_return!(type_ >= 0, neg(Errno::EINVAL));
    // SAFETY: NULL, or a C string, or as long as the caller says.
    let path = unsafe {
        match (path.is_null(), length) {
            (true, _) => None,
            (false, 0) => Some(CStr::from_ptr(path).to_bytes()),
            (false, _) => Some(slice::from_raw_parts(path.cast(), length)),
        }
    };
    // SAFETY: only used for this call.
    daemon::sd_is_socket_unix(unsafe { borrow_fd(fd) }, type_, listening(l), path).into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_is_mq(fd: c_int, path: *const c_char) -> c_int {
    if fd < 0 {
        return neg(Errno::EBADF);
    }
    (|| {
        // SAFETY: only used for this call.
        let fd_ = unsafe { borrow_fd(fd) };
        fd_validate(fd_)?;
        let mut attr = MaybeUninit::uninit();
        // SAFETY: a place for the attributes, which nobody reads.
        match Errno::result(unsafe { libc::mq_getattr(fd, attr.as_mut_ptr()) }) {
            // It is a descriptor, so it is one of something else.
            Err(Errno::EBADF) => return Ok(false),
            r => r?,
        };
        // SAFETY: a C string or NULL.
        let Some(path) = unsafe { opt_str(path) }? else {
            return Ok(true);
        };
        assert_return!(path_is_absolute(path), Err(Errno::EINVAL));
        let queue = stat(format!("/dev/mqueue{path}").as_str())?;
        Ok(stat_inode_same(&fstat(fd_)?, &queue))
    })()
    .into_c()
}

/// Common to all that notify: also a mistake of the caller unsets the variable, if that was asked for.
///
/// # Safety
///
/// `state` is NULL or a C string, and there are `n_fds` descriptors at `fds`.
unsafe fn notify(
    pid: libc::pid_t,
    unset_environment: c_int,
    state: *const c_char,
    fds: *const c_int,
    n_fds: usize,
) -> c_int {
    let unset = unset_environment != 0;
    let r = (|| {
        assert_return!(!state.is_null(), Err(Errno::EINVAL));
        assert_return!(!fds.is_null() || n_fds == 0, Err(Errno::EINVAL));
        // Before the first look at them: with such a number it is likely that there are not as many.
        if n_fds > daemon::SCM_MAX_FD {
            return Err(Errno::E2BIG);
        }
        // SAFETY: see above. The descriptors are only used for this call.
        unsafe {
            let fds = if n_fds == 0 {
                &[]
            } else {
                slice::from_raw_parts(fds, n_fds)
            };
            // There is no BorrowedFd of a negative number. The kernel says the same about one that nobody can have opened.
            let fds: Vec<_> = fds
                .iter()
                .map(|fd| borrow_fd(if *fd < 0 { c_int::MAX } else { *fd }))
                .collect();
            let state = CStr::from_ptr(state).to_bytes();
            daemon::sd_pid_notify_with_fds(pid, false, state, &fds)
        }
    })();
    if unset {
        let _ = set_unset_env("NOTIFY_SOCKET", None, true);
    }
    r.into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_notify(unset_environment: c_int, state: *const c_char) -> c_int {
    // SAFETY: a C string or NULL.
    unsafe { notify(0, unset_environment, state, std::ptr::null(), 0) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_pid_notify(
    pid: libc::pid_t,
    unset_environment: c_int,
    state: *const c_char,
) -> c_int {
    // SAFETY: a C string or NULL.
    unsafe { notify(pid, unset_environment, state, std::ptr::null(), 0) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_pid_notify_with_fds(
    pid: libc::pid_t,
    unset_environment: c_int,
    state: *const c_char,
    fds: *const c_int,
    n_fds: c_uint,
) -> c_int {
    // SAFETY: a C string or NULL, and as many descriptors as the caller says.
    unsafe { notify(pid, unset_environment, state, fds, n_fds as usize) }
}

/// # Safety
///
/// Like [`notify`], and the arguments fit `format`.
unsafe fn notifyf(
    pid: libc::pid_t,
    unset_environment: c_int,
    fds: *const c_int,
    n_fds: usize,
    format: *const c_char,
    ap: VaList<'_>,
) -> c_int {
    // SAFETY: see above.
    unsafe {
        match Formatted::new(format, ap) {
            Ok(state) => notify(pid, unset_environment, state.as_ptr(), fds, n_fds),
            Err(e) => {
                if unset_environment != 0 {
                    let _ = set_unset_env("NOTIFY_SOCKET", None, true);
                }
                neg(e)
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_notifyf(
    unset_environment: c_int,
    format: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: the caller's arguments fit the format.
    unsafe { notifyf(0, unset_environment, std::ptr::null(), 0, format, args) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_pid_notifyf(
    pid: libc::pid_t,
    unset_environment: c_int,
    format: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: the caller's arguments fit the format.
    unsafe { notifyf(pid, unset_environment, std::ptr::null(), 0, format, args) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_pid_notifyf_with_fds(
    pid: libc::pid_t,
    unset_environment: c_int,
    fds: *const c_int,
    n_fds: usize,
    format: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: the caller's arguments fit the format, and there are as many descriptors as the caller says.
    unsafe { notifyf(pid, unset_environment, fds, n_fds, format, args) }
}

#[unsafe(no_mangle)]
pub extern "C" fn sd_pid_notify_barrier(
    pid: libc::pid_t,
    unset_environment: c_int,
    timeout: u64,
) -> c_int {
    daemon::sd_pid_notify_barrier(pid, unset_environment != 0, timeout).into_c()
}

#[unsafe(no_mangle)]
pub extern "C" fn sd_notify_barrier(unset_environment: c_int, timeout: u64) -> c_int {
    daemon::sd_notify_barrier(unset_environment != 0, timeout).into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_pidfd_get_inode_id(pidfd: c_int, ret: *mut u64) -> c_int {
    assert_return!(pidfd >= 0, neg(Errno::EBADF));
    (|| {
        if !pidfd_check_pidfs(None).unwrap_or(false) {
            return Err(Errno::EOPNOTSUPP);
        }
        // SAFETY: only used for this call.
        let pidfd = unsafe { borrow_fd(pidfd) };
        // There are pidfs, so this is a descriptor of something else.
        if !fd_is_fs_type(pidfd, PID_FS_MAGIC)? {
            return Err(Errno::EBADF);
        }
        // SAFETY: a place for the result or NULL.
        pidfd_get_inode_id(pidfd).map(|id| unsafe { put(ret, id) })
    })()
    .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_watchdog_enabled(unset_environment: c_int, usec: *mut u64) -> c_int {
    daemon::sd_watchdog_enabled(unset_environment != 0)
        .map(|u| {
            u.is_some_and(|u| {
                // SAFETY: a place for the result or NULL.
                unsafe { put(usec, u) };
                true
            })
        })
        .into_c()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn inet() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (fd, port) = (l.as_raw_fd(), l.local_addr().unwrap().port());
        let is = |family, listening, port| sd_is_socket_inet(fd, family, 0, listening, port);
        assert_eq!(is(0, -1, 0), 1);
        assert_eq!(is(libc::AF_INET, 1, port), 1);
        assert_eq!(is(libc::AF_INET6, 1, port), 0);
        assert_eq!(is(libc::AF_INET, 0, port), 0);
        assert_eq!(is(libc::AF_INET, 1, port ^ 1), 0);
        assert_eq!(is(libc::AF_UNIX, 1, 0), -libc::EINVAL);
    }
}
