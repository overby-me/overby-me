//! `sd-login.h`

use std::ffi::{c_char, c_int, c_uint};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, OwnedFd};
use std::ptr;

use nix::sys::inotify::{InitFlags, Inotify};
use sd_basic::cgroup_util as cg;
use sd_basic::fd_util::borrow_fd;
use sd_basic::inotify_util::inotify_add_watch;
use sd_basic::io_util::flush_fd;
use sd_basic::pidfd_util::{pidfd_get_pid, pidfd_verify_pid};
use sd_basic::pidref::PidRef;
use sd_basic::sd_login::{self as login, Require, no_data};
use sd_basic::socket_address::getpeercred;
use sd_basic::socket_util::getpeerpidref;
use sd_basic::time::Usec;
use sd_basic::{Errno, Result};

use crate::ffi::{IntoC, array, assert_return, neg, opt_str, put, strdup, strv};

/// # Safety
///
/// `ret` is NULL or valid for writes.
unsafe fn put_string(ret: *mut *mut c_char, s: Result<String>) -> c_int {
    s.and_then(|s| {
        if !ret.is_null() {
            // SAFETY: see above.
            unsafe { ret.write(strdup(s)?) };
        }
        Ok(())
    })
    .into_c()
}

/// # Safety
///
/// `ret` is NULL or valid for writes.
unsafe fn put_value<T>(ret: *mut T, value: Result<T>) -> c_int {
    // SAFETY: see above.
    value.map(|value| unsafe { put(ret, value) }).into_c()
}

fn count(n: usize) -> Result<c_int> {
    c_int::try_from(n).map_err(|_e| Errno::EOVERFLOW)
}

/// Returns the number of strings. An empty list is NULL.
///
/// # Safety
///
/// `ret` is NULL or valid for writes.
unsafe fn put_strv(ret: *mut *mut *mut c_char, l: Result<Vec<String>>) -> c_int {
    l.and_then(|l| {
        let n = count(l.len())?;
        if !ret.is_null() {
            let l = if n == 0 { ptr::null_mut() } else { strv(&l)? };
            // SAFETY: see above.
            unsafe { ret.write(l) };
        }
        Ok(n)
    })
    .into_c()
}

/// Returns the number of elements. An empty array is NULL.
///
/// # Safety
///
/// `ret` is NULL or valid for writes.
unsafe fn put_array<T: Copy>(ret: *mut *mut T, l: Result<Vec<T>>) -> c_int {
    l.and_then(|l| {
        let n = count(l.len())?;
        if !ret.is_null() {
            let l = if n == 0 { ptr::null_mut() } else { array(&l)? };
            // SAFETY: see above.
            unsafe { ret.write(l) };
        }
        Ok(n)
    })
    .into_c()
}

/// Inside of the library the root of the hierarchy is the empty string.
fn or_root(path: String) -> String {
    if path.is_empty() { "/".into() } else { path }
}

/// What a process is in, found by its PID, by a pidfd, or as the other end of a socket. The last one does not translate the errors.
macro_rules! of_process {
    ($($pid:ident $pidfd:ident $peer:ident: $t:ty, $put:ident, $get:expr, $error:expr, $peer_get:expr;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $pid(pid: libc::pid_t, ret: *mut $t) -> c_int {
            assert_return!(pid >= 0, neg(Errno::EINVAL));
            // SAFETY: a place for the result or NULL.
            unsafe { $put(ret, $get(pid).map_err($error)) }
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $pidfd(pidfd: c_int, ret: *mut $t) -> c_int {
            assert_return!(pidfd >= 0, neg(Errno::EBADF));
            // SAFETY: only used for this call, and a place for the result or NULL.
            unsafe { $put(ret, by_pidfd(borrow_fd(pidfd), |pid| $get(pid).map_err($error))) }
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $peer(fd: c_int, ret: *mut $t) -> c_int {
            assert_return!(fd >= 0, neg(Errno::EBADF));
            // SAFETY: only used for this call, and a place for the result or NULL.
            unsafe { $put(ret, $peer_get(borrow_fd(fd))) }
        }
    )*};
}

fn by_pidfd<T>(pidfd: BorrowedFd<'_>, get: impl Fn(libc::pid_t) -> Result<T>) -> Result<T> {
    let pid = pidfd_get_pid(pidfd)?;
    let found = get(pid)?;
    // Nobody else may have got the number in the meantime.
    pidfd_verify_pid(pidfd, pid)?;
    Ok(found)
}

fn by_peer<T>(get: impl Fn(&PidRef) -> Result<T>) -> impl Fn(BorrowedFd<'_>) -> Result<T> {
    move |fd| get(&getpeerpidref(fd)?)
}

fn by_peer_pid<T>(get: impl Fn(libc::pid_t) -> Result<T>) -> impl Fn(BorrowedFd<'_>) -> Result<T> {
    move |fd| get(getpeercred(fd)?.pid)
}

of_process! {
    sd_pid_get_session sd_pidfd_get_session sd_peer_get_session: *mut c_char,
        put_string, cg::cg_pid_get_session, no_data, by_peer(cg::cg_pidref_get_session);
    sd_pid_get_unit sd_pidfd_get_unit sd_peer_get_unit: *mut c_char,
        put_string, cg::cg_pid_get_unit, no_data, by_peer(cg::cg_pidref_get_unit);
    sd_pid_get_user_unit sd_pidfd_get_user_unit sd_peer_get_user_unit: *mut c_char,
        put_string, cg::cg_pid_get_user_unit, no_data, by_peer_pid(cg::cg_pid_get_user_unit);
    sd_pid_get_machine_name sd_pidfd_get_machine_name sd_peer_get_machine_name: *mut c_char,
        put_string, cg::cg_pid_get_machine_name, no_data, by_peer_pid(cg::cg_pid_get_machine_name);
    sd_pid_get_slice sd_pidfd_get_slice sd_peer_get_slice: *mut c_char,
        put_string, cg::cg_pid_get_slice, no_data, by_peer_pid(cg::cg_pid_get_slice);
    sd_pid_get_user_slice sd_pidfd_get_user_slice sd_peer_get_user_slice: *mut c_char,
        put_string, cg::cg_pid_get_user_slice, no_data, by_peer_pid(cg::cg_pid_get_user_slice);
    sd_pid_get_owner_uid sd_pidfd_get_owner_uid sd_peer_get_owner_uid: libc::uid_t,
        put_value, cg::cg_pid_get_owner_uid, no_data, by_peer(cg::cg_pidref_get_owner_uid);
    sd_pid_get_cgroup sd_pidfd_get_cgroup sd_peer_get_cgroup: *mut c_char,
        put_string, |pid| cg::cg_pid_get_path(pid).map(or_root), std::convert::identity,
        by_peer(|p| cg::cg_pidref_get_path(p).map(or_root));
}

macro_rules! of_session {
    ($($name:ident: $t:ty, $put:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(session: *const c_char, ret: *mut $t) -> c_int {
            // SAFETY: a C string or NULL, and a place for the result or NULL.
            unsafe { $put(ret, opt_str(session).and_then(|s| login::$name(s))) }
        }
    )*};
}

of_session! {
    sd_session_get_state: *mut c_char, put_string;
    sd_session_get_username: *mut c_char, put_string;
    sd_session_get_seat: *mut c_char, put_string;
    sd_session_get_tty: *mut c_char, put_string;
    sd_session_get_service: *mut c_char, put_string;
    sd_session_get_type: *mut c_char, put_string;
    sd_session_get_class: *mut c_char, put_string;
    sd_session_get_desktop: *mut c_char, put_string;
    sd_session_get_display: *mut c_char, put_string;
    sd_session_get_remote_user: *mut c_char, put_string;
    sd_session_get_remote_host: *mut c_char, put_string;
    sd_session_get_uid: libc::uid_t, put_value;
    sd_session_get_start_time: Usec, put_value;
    sd_session_get_vt: c_uint, put_value;
    sd_session_get_leader: libc::pid_t, put_value;
    sd_session_get_extra_device_access: *mut *mut c_char, put_strv;
}

/// Whether something is so, for a session or a seat.
macro_rules! questions {
    ($($name:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(of: *const c_char) -> c_int {
            // SAFETY: a C string or NULL.
            unsafe { opt_str(of) }.and_then(|s| login::$name(s)).into_c()
        }
    )*};
}

questions! {
    sd_session_is_active;
    sd_session_is_remote;
    sd_seat_can_tty;
    sd_seat_can_graphical;
}

#[unsafe(no_mangle)]
pub extern "C" fn sd_seat_can_multi_session(_seat: *const c_char) -> c_int {
    1
}

macro_rules! of_user {
    ($($name:ident: $t:ty, $put:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(uid: libc::uid_t, ret: *mut $t) -> c_int {
            // SAFETY: a place for the result or NULL.
            unsafe { $put(ret, login::$name(uid)) }
        }
    )*};
}

of_user! {
    sd_uid_get_state: *mut c_char, put_string;
    sd_uid_get_display: *mut c_char, put_string;
    sd_uid_get_login_time: Usec, put_value;
}

fn require(require_active: c_int) -> Require {
    match require_active {
        0 => Require::Online,
        1.. => Require::Active,
        _ => Require::Any,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_uid_get_sessions(
    uid: libc::uid_t,
    require_active: c_int,
    ret: *mut *mut *mut c_char,
) -> c_int {
    // SAFETY: a place for the result or NULL.
    unsafe {
        put_strv(
            ret,
            login::sd_uid_get_sessions(uid, require(require_active)),
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_uid_get_seats(
    uid: libc::uid_t,
    require_active: c_int,
    ret: *mut *mut *mut c_char,
) -> c_int {
    // SAFETY: a place for the result or NULL.
    unsafe { put_strv(ret, login::sd_uid_get_seats(uid, require(require_active))) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_uid_is_on_seat(
    uid: libc::uid_t,
    require_active: c_int,
    seat: *const c_char,
) -> c_int {
    // SAFETY: a C string or NULL.
    unsafe { opt_str(seat) }
        .and_then(|seat| login::sd_uid_is_on_seat(uid, require_active != 0, seat))
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_seat_get_active(
    seat: *const c_char,
    ret_session: *mut *mut c_char,
    ret_uid: *mut libc::uid_t,
) -> c_int {
    // SAFETY: a C string or NULL.
    let active = unsafe { opt_str(seat) }.and_then(login::sd_seat_get_active);
    active
        .and_then(|(session, uid)| {
            // Only what the caller asks for has to be there.
            if !ret_session.is_null() && session.is_none() || !ret_uid.is_null() && uid.is_none() {
                return Err(Errno::ENODATA);
            }
            // SAFETY: places for the results or NULL.
            unsafe {
                if let Some(session) = session.filter(|_| !ret_session.is_null()) {
                    ret_session.write(strdup(session)?);
                }
                if let Some(uid) = uid {
                    put(ret_uid, uid);
                }
            }
            Ok(())
        })
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_seat_get_sessions(
    seat: *const c_char,
    ret_sessions: *mut *mut *mut c_char,
    ret_uids: *mut *mut libc::uid_t,
    ret_n_uids: *mut c_uint,
) -> c_int {
    // SAFETY: a C string or NULL.
    let found = unsafe { opt_str(seat) }.and_then(login::sd_seat_get_sessions);
    found
        .and_then(|l| {
            let uids: Option<Vec<_>> = l.iter().map(|(_, uid)| *uid).collect();
            let sessions: Vec<_> = l.into_iter().map(|(session, _)| session).collect();
            let n = count(sessions.len())?;
            // SAFETY: places for the results or NULL.
            unsafe {
                let r = put_array(ret_uids, Ok(uids.unwrap_or_default()));
                if r < 0 {
                    return Ok(r);
                }
                let r = put_strv(ret_sessions, Ok(sessions));
                if r < 0 {
                    if !ret_uids.is_null() {
                        libc::free(ret_uids.replace(ptr::null_mut()).cast());
                    }
                    return Ok(r);
                }
                put(ret_n_uids, n.cast_unsigned());
            }
            Ok(n)
        })
        .into_c()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_get_seats(ret: *mut *mut *mut c_char) -> c_int {
    // SAFETY: a place for the result or NULL.
    unsafe { put_strv(ret, login::sd_get_seats()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_get_sessions(ret: *mut *mut *mut c_char) -> c_int {
    // SAFETY: a place for the result or NULL.
    unsafe { put_strv(ret, login::sd_get_sessions()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_get_machine_names(ret: *mut *mut *mut c_char) -> c_int {
    // SAFETY: a place for the result or NULL.
    unsafe { put_strv(ret, login::sd_get_machine_names()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_get_uids(ret: *mut *mut libc::uid_t) -> c_int {
    // SAFETY: a place for the result or NULL.
    unsafe { put_array(ret, login::sd_get_uids()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_machine_get_class(
    machine: *const c_char,
    ret: *mut *mut c_char,
) -> c_int {
    // SAFETY: a C string or NULL, which is as invalid as the empty string, and a place for the result or NULL.
    unsafe {
        let machine = opt_str(machine).map(Option::unwrap_or_default);
        put_string(ret, machine.and_then(login::sd_machine_get_class))
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_machine_get_ifindices(
    machine: *const c_char,
    ret: *mut *mut c_int,
) -> c_int {
    // SAFETY: likewise.
    unsafe {
        let machine = opt_str(machine).map(Option::unwrap_or_default);
        put_array(ret, machine.and_then(login::sd_machine_get_ifindices))
    }
}

/// Never exists: the pointer is the number of an inotify descriptor plus one.
pub enum sd_login_monitor {}

fn monitor_fd(m: *mut sd_login_monitor) -> c_int {
    m.addr() as c_int - 1
}

const CATEGORIES: [(&str, &str); 4] = [
    ("seat", "/run/systemd/seats/"),
    ("session", "/run/systemd/sessions/"),
    ("uid", "/run/systemd/users/"),
    ("machine", "/run/systemd/machines/"),
];

fn monitor_new(category: Option<&str>) -> Result<OwnedFd> {
    let fd: OwnedFd = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)?.into();
    let mut good = false;
    for (_, path) in CATEGORIES
        .iter()
        .filter(|(name, _)| category.is_none_or(|c| c == *name))
    {
        inotify_add_watch(fd.as_fd(), path, libc::IN_MOVED_TO | libc::IN_DELETE)?;
        good = true;
    }
    if good { Ok(fd) } else { Err(Errno::EINVAL) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_login_monitor_new(
    category: *const c_char,
    ret: *mut *mut sd_login_monitor,
) -> c_int {
    assert_return!(!ret.is_null(), neg(Errno::EINVAL));
    // SAFETY: a C string or NULL, and a place for the result.
    unsafe {
        opt_str(category)
            .and_then(monitor_new)
            .map(|fd| {
                debug_assert!(fd.as_raw_fd() >= 0, "descriptors are not negative");
                let m = fd.into_raw_fd().cast_unsigned() as usize + 1;
                ret.write(ptr::without_provenance_mut(m));
            })
            .into_c()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_login_monitor_unref(m: *mut sd_login_monitor) -> *mut sd_login_monitor {
    if !m.is_null() {
        // SAFETY: the descriptor belongs to the monitor.
        unsafe { libc::close(monitor_fd(m)) };
    }
    ptr::null_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_login_monitor_flush(m: *mut sd_login_monitor) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    // SAFETY: open as long as the monitor is there.
    flush_fd(unsafe { borrow_fd(monitor_fd(m)) })
        .map(|_n| ())
        .into_c()
}

#[unsafe(no_mangle)]
pub extern "C" fn sd_login_monitor_get_fd(m: *mut sd_login_monitor) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    monitor_fd(m)
}

#[unsafe(no_mangle)]
pub extern "C" fn sd_login_monitor_get_events(m: *mut sd_login_monitor) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    libc::POLLIN.into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sd_login_monitor_get_timeout(
    m: *mut sd_login_monitor,
    ret_timeout_usec: *mut u64,
) -> c_int {
    assert_return!(!m.is_null(), neg(Errno::EINVAL));
    assert_return!(!ret_timeout_usec.is_null(), neg(Errno::EINVAL));
    // SAFETY: a place for the result.
    unsafe { ret_timeout_usec.write(u64::MAX) };
    0
}
