//! Who is logged in: an array of records in a file, each with a lock while it changes.
use crate::errno::{check, fail, set};
use crate::util::{global, sys};
use core::ffi::{c_char, c_int};
use core::ptr::null_mut;
use libc::{
    utmpx, BOOT_TIME, DEAD_PROCESS, INIT_PROCESS, LOGIN_PROCESS, NEW_TIME, OLD_TIME, RUN_LVL,
    USER_PROCESS,
};

const SIZE: usize = size_of::<utmpx>();

struct State {
    path: [u8; libc::PATH_MAX as usize],
    fd: c_int,
    writable: bool,
    /// Behind the record that was read last.
    at: i64,
    record: utmpx,
}

static mut STATE: State = {
    let mut path = [0; libc::PATH_MAX as usize];
    let default = b"/var/run/utmp";
    let mut i = 0;
    while i < default.len() {
        path[i] = default[i];
        i += 1;
    }
    State {
        path,
        fd: -1,
        writable: false,
        at: 0,
        // SAFETY: a structure of numbers.
        record: unsafe { core::mem::zeroed() },
    }
};

/// Not for several threads at once, as POSIX says about all of these.
unsafe fn state() -> &'static mut State {
    global(&raw mut STATE)
}

unsafe fn lock(fd: c_int, kind: c_int) -> bool {
    let mut l: libc::flock = core::mem::zeroed();
    l.l_type = kind as i16;
    // It waits ten seconds at most, since anybody who can read the file can lock it.
    for _ in 0..100 {
        let r = sys!(libc::SYS_fcntl, fd, libc::F_SETLK, &raw const l);
        if r == 0 {
            return true;
        }
        if r != -(libc::EAGAIN as isize) && r != -(libc::EACCES as isize) {
            break;
        }
        crate::calls::usleep(100_000);
    }
    false
}

unsafe fn open(write: bool) -> bool {
    let s = state();
    if s.fd >= 0 && (s.writable || !write) {
        return true;
    }
    let flags = libc::O_CLOEXEC | if write { libc::O_RDWR } else { libc::O_RDONLY };
    let fd = check(sys!(
        libc::SYS_openat,
        libc::AT_FDCWD,
        s.path.as_ptr(),
        flags,
        0
    )) as c_int;
    if fd < 0 {
        return false;
    }
    if s.fd >= 0 {
        crate::calls::close(s.fd);
    } else {
        s.at = 0;
    }
    (s.fd, s.writable) = (fd, write);
    true
}

#[no_mangle]
pub unsafe extern "C" fn utmpxname(path: *const c_char) -> c_int {
    let new = crate::util::bytes(path);
    endutxent();
    let s = state();
    if new.len() >= s.path.len() {
        return fail(libc::ENAMETOOLONG);
    }
    s.path[..new.len()].copy_from_slice(new);
    s.path[new.len()] = 0;
    0
}

#[no_mangle]
pub unsafe extern "C" fn setutxent() {
    state().at = 0;
}

#[no_mangle]
pub unsafe extern "C" fn endutxent() {
    let s = state();
    if s.fd >= 0 {
        crate::calls::close(s.fd);
        s.fd = -1;
    }
    s.at = 0;
}

unsafe fn next() -> bool {
    let s = state();
    if sys!(libc::SYS_pread64, s.fd, &raw mut s.record, SIZE, s.at) != SIZE as isize {
        return false;
    }
    s.at += SIZE as i64;
    true
}

#[no_mangle]
pub unsafe extern "C" fn getutxent() -> *mut utmpx {
    if !open(false) || !lock(state().fd, libc::F_RDLCK) {
        return null_mut();
    }
    let found = next();
    lock(state().fd, libc::F_UNLCK);
    if found {
        &raw mut state().record
    } else {
        null_mut()
    }
}

fn is_event(kind: i16) -> bool {
    matches!(kind, RUN_LVL | BOOT_TIME | OLD_TIME | NEW_TIME)
}

fn is_process(kind: i16) -> bool {
    matches!(
        kind,
        INIT_PROCESS | LOGIN_PROCESS | USER_PROCESS | DEAD_PROCESS
    )
}

/// Whether `r` is the one that `id` asks for: the same event, or the same terminal.
unsafe fn is_same(r: &utmpx, id: &utmpx) -> bool {
    if is_event(id.ut_type) {
        return r.ut_type == id.ut_type;
    }
    if !is_process(r.ut_type) {
        return false;
    }
    if r.ut_id[0] != 0 && id.ut_id[0] != 0 {
        return crate::mem::strncmp(r.ut_id.as_ptr(), id.ut_id.as_ptr(), r.ut_id.len()) == 0;
    }
    crate::mem::strncmp(r.ut_line.as_ptr(), id.ut_line.as_ptr(), r.ut_line.len()) == 0
}

#[no_mangle]
pub unsafe extern "C" fn getutxid(id: *const utmpx) -> *mut utmpx {
    if !is_event((*id).ut_type) && !is_process((*id).ut_type) {
        set(libc::EINVAL);
        return null_mut();
    }
    if !open(false) || !lock(state().fd, libc::F_RDLCK) {
        return null_mut();
    }
    let found = loop {
        if !next() {
            set(libc::ESRCH);
            break null_mut();
        }
        if is_same(&state().record, &*id) {
            break &raw mut state().record;
        }
    };
    lock(state().fd, libc::F_UNLCK);
    found
}

/// Takes the place of the record for the same terminal or event, or goes to the end.
#[no_mangle]
pub unsafe extern "C" fn pututxline(new: *const utmpx) -> *mut utmpx {
    let new = *new;
    if !open(true) || !lock(state().fd, libc::F_WRLCK) {
        return null_mut();
    }
    let s = state();
    // The record that the caller has just looked for is in front of us, if there is one.
    let mut found = false;
    if s.at >= SIZE as i64 {
        s.at -= SIZE as i64;
        found = next() && is_same(&s.record, &new);
    }
    while !found && next() {
        found = is_same(&s.record, &new);
    }
    let at = if found {
        s.at - SIZE as i64
    } else {
        let end = sys!(libc::SYS_lseek, s.fd, 0, libc::SEEK_END) as i64;
        end - end % SIZE as i64
    };
    let done = check(sys!(libc::SYS_pwrite64, s.fd, &raw const new, SIZE, at)) == SIZE as isize;
    if !done && !found {
        sys!(libc::SYS_ftruncate, s.fd, at);
    }
    lock(s.fd, libc::F_UNLCK);
    if !done {
        return null_mut();
    }
    (s.at, s.record) = (at + SIZE as i64, new);
    &raw mut s.record
}

#[no_mangle]
pub unsafe extern "C" fn updwtmpx(path: *const c_char, r: *const utmpx) {
    let fd = check(sys!(
        libc::SYS_openat,
        libc::AT_FDCWD,
        path,
        libc::O_WRONLY | libc::O_CLOEXEC,
        0
    )) as c_int;
    if fd < 0 {
        return;
    }
    if lock(fd, libc::F_WRLCK) {
        let end = sys!(libc::SYS_lseek, fd, 0, libc::SEEK_END) as i64;
        let at = end - end % SIZE as i64;
        if sys!(libc::SYS_pwrite64, fd, r, SIZE, at) != SIZE as isize {
            sys!(libc::SYS_ftruncate, fd, at);
        }
    }
    crate::calls::close(fd);
}
