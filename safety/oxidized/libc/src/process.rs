use crate::errno::{check, fail, get, set};
use crate::util::{bytes, sys, Line};
use core::ffi::{c_char, c_int, c_long, c_void};
use core::ptr::{null, null_mut};
use libc::{pid_t, EACCES, EINVAL, ENOENT, ENOEXEC, ENOTDIR};

/// The end of a program that must not go on. The first signal is for its handler, the second for the case that it returns.
pub fn die() -> ! {
    // SAFETY: it asks nothing of its caller.
    unsafe { end_by_signal() };
    crate::arch::trap()
}

unsafe fn end_by_signal() {
    let mut all: libc::sigset_t = core::mem::zeroed();
    crate::signal::sigaddset(&raw mut all, libc::SIGABRT);
    crate::signal::sigprocmask(libc::SIG_UNBLOCK, &raw const all, null_mut());
    crate::signal::raise(libc::SIGABRT);
    crate::signal::signal(libc::SIGABRT, libc::SIG_DFL);
    crate::signal::raise(libc::SIGABRT);
}

#[no_mangle]
pub extern "C" fn abort() -> ! {
    die()
}

/// What C code calls that was compiled with a stack protector, when a function has written beyond its variables.
#[no_mangle]
pub extern "C" fn __stack_chk_fail() -> ! {
    let mut line = Line::new();
    line.push(b"libc: a function has written beyond its variables\n");
    line.write_to(2);
    die()
}

#[no_mangle]
pub unsafe extern "C" fn fork() -> pid_t {
    crate::sync::run_at_fork(0);
    crate::malloc::lock_for_fork();
    let r = sys!(libc::SYS_clone, libc::SIGCHLD, 0, 0, 0, 0);
    if r == 0 {
        crate::thread::start_child();
    }
    crate::malloc::unlock_after_fork();
    crate::sync::run_at_fork(if r == 0 { 2 } else { 1 });
    check(r) as pid_t
}

#[no_mangle]
pub unsafe extern "C" fn vfork() -> pid_t {
    fork()
}

/// With variable arguments in C, which are in the same places.
#[no_mangle]
pub unsafe extern "C" fn clone(
    f: Option<unsafe extern "C" fn(*mut c_void) -> c_int>,
    stack: *mut c_void,
    flags: c_int,
    arg: *mut c_void,
    ptid: *mut c_int,
    tls: *mut c_void,
    ctid: *mut c_int,
) -> c_int {
    let Some(f) = f.filter(|_| !stack.is_null()) else {
        return fail(EINVAL);
    };
    check(crate::arch::clone(f, stack, flags as u32 as usize, arg, ptid, tls, ctid) as isize)
        as c_int
}

#[no_mangle]
pub unsafe extern "C" fn execv(path: *const c_char, argv: *const *const c_char) -> c_int {
    crate::calls::execve(path, argv, crate::env::environ.cast())
}

/// Without `#!` a file is a script for the shell.
unsafe fn script(path: *const c_char, argv: *const *const c_char, envp: *const *const c_char) {
    let mut n = 0;
    while !argv.is_null() && !(*argv.add(n)).is_null() {
        n += 1;
    }
    let size = (n + 3) * size_of::<*const c_char>();
    // Not malloc(): it may be the child of a process with threads.
    let p = sys!(
        libc::SYS_mmap,
        0,
        size,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
        -1_i32,
        0
    );
    if p < 0 && p > -4096 {
        return;
    }
    let new = p as *mut *const c_char;
    *new = c"/bin/sh".as_ptr();
    *new.add(1) = path;
    for i in 1..n.max(1) {
        *new.add(i + 1) = *argv.add(i);
    }
    crate::calls::execve(c"/bin/sh".as_ptr(), new.cast_const(), envp);
    sys!(libc::SYS_munmap, p, size);
}

#[no_mangle]
pub unsafe extern "C" fn execvpe(
    file: *const c_char,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let name = bytes(file);
    if name.is_empty() {
        return fail(ENOENT);
    }
    if name.contains(&b'/') {
        crate::calls::execve(file, argv, envp);
        if get() == ENOEXEC {
            script(file, argv, envp);
        }
        return -1;
    }
    let path = crate::env::getenv(c"PATH".as_ptr());
    let path = if path.is_null() {
        b"/bin:/usr/bin"
    } else {
        bytes(path)
    };
    let mut denied = false;
    let mut buffer = [0_u8; libc::PATH_MAX as usize];
    for dir in path.split(|c| *c == b':') {
        let slash = usize::from(!dir.is_empty());
        let len = dir.len() + slash + name.len();
        if len >= buffer.len() {
            continue;
        }
        buffer[..dir.len()].copy_from_slice(dir);
        buffer[dir.len()] = b'/';
        buffer[dir.len() + slash..len].copy_from_slice(name);
        buffer[len] = 0;
        crate::calls::execve(buffer.as_ptr().cast(), argv, envp);
        match get() {
            ENOEXEC => {
                script(buffer.as_ptr().cast(), argv, envp);
                return -1;
            }
            EACCES => denied = true,
            ENOENT | ENOTDIR | libc::ESTALE | libc::ENODEV | libc::ETIMEDOUT => {}
            _ => return -1,
        }
    }
    if denied {
        set(EACCES);
    }
    -1
}

#[no_mangle]
pub unsafe extern "C" fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int {
    execvpe(file, argv, crate::env::environ.cast())
}

#[no_mangle]
pub unsafe extern "C" fn fexecve(
    fd: c_int,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    crate::calls::execveat(fd, c"".as_ptr(), argv, envp, libc::AT_EMPTY_PATH)
}

#[no_mangle]
pub unsafe extern "C" fn daemon(stay: c_int, keep: c_int) -> c_int {
    match fork() {
        -1 => return -1,
        0 => {}
        _ => crate::calls::_exit(0),
    }
    if crate::calls::setsid() < 0 {
        return -1;
    }
    if stay == 0 {
        crate::calls::chdir(c"/".as_ptr());
    }
    if keep == 0 {
        let fd = crate::calls::open(c"/dev/null".as_ptr(), libc::O_RDWR, 0);
        if fd < 0 {
            return -1;
        }
        for i in 0..3 {
            crate::calls::dup2(fd, i);
        }
        if fd > 2 {
            crate::calls::close(fd);
        }
    }
    0
}

/// The process that a descriptor stands for: -1 with ESRCH if it is gone, or with EREMOTE if it is not in our namespace.
#[no_mangle]
pub unsafe extern "C" fn pidfd_getpid(fd: c_int) -> pid_t {
    if fd < 0 {
        return fail(libc::EBADF);
    }
    let mut path = Line::new();
    let _ = core::fmt::write(&mut path, format_args!("/proc/self/fdinfo/{fd}"));
    let Some(file) = crate::util::File::read(path.as_ptr(), 1 << 16) else {
        return fail(if crate::calls::fcntl(fd, libc::F_GETFD, 0) < 0 {
            libc::EBADF
        } else {
            ENOENT
        });
    };
    for line in file.as_bytes().split(|c| *c == b'\n') {
        let Some(value) = line.strip_prefix(b"Pid:").map(<[u8]>::trim_ascii) else {
            continue;
        };
        return match value {
            b"-1" => fail(libc::ESRCH),
            b"0" => fail(libc::EREMOTE),
            v => crate::util::number(v)
                .and_then(|n| pid_t::try_from(n).ok())
                .unwrap_or_else(|| fail(libc::EBADF)),
        };
    }
    fail(EINVAL)
}

#[no_mangle]
pub unsafe extern "C" fn times(t: *mut c_void) -> c_long {
    check(sys!(libc::SYS_times, t)) as c_long
}

#[no_mangle]
pub unsafe extern "C" fn clock_getcpuclockid(pid: pid_t, clock: *mut libc::clockid_t) -> c_int {
    // MAKE_PROCESS_CPUCLOCK(pid, CPUCLOCK_SCHED)
    let id = (!pid << 3) | 2;
    let r = sys!(libc::SYS_clock_getres, id, null::<libc::timespec>());
    if r < 0 {
        return if r == -(EINVAL as isize) {
            libc::ESRCH
        } else {
            -r as c_int
        };
    }
    *clock = if pid == 0 {
        libc::CLOCK_PROCESS_CPUTIME_ID
    } else {
        id
    };
    0
}
