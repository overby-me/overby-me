use crate::errno::{check, fail};
use crate::util::sys;
use core::ffi::{c_int, c_void};
use core::ptr::{null, null_mut};
use libc::{pid_t, siginfo_t, sigset_t, sigval, timespec, EINVAL};

/// The two signals that glibc keeps for itself. Nothing here uses them, but the numbers of the others are an interface: `SIGRTMIN+3` halts PID 1.
const RESERVED: u64 = 1 << 31 | 1 << 32;
const RT_MIN: c_int = 34;
const RT_MAX: c_int = 64;
const SA_RESTORER: u64 = 0x0400_0000;

/// What the kernel takes for `struct sigaction`.
#[repr(C)]
struct Action {
    handler: usize,
    flags: u64,
    restorer: usize,
    mask: u64,
}

unsafe fn word<'a>(set: *mut sigset_t) -> &'a mut u64 {
    &mut *set.cast()
}

#[no_mangle]
pub extern "C" fn __libc_current_sigrtmin() -> c_int {
    RT_MIN
}

#[no_mangle]
pub extern "C" fn __libc_current_sigrtmax() -> c_int {
    RT_MAX
}

/// The kernel's numbers, without the check for the two that are reserved.
pub unsafe fn set_action(
    sig: c_int,
    new: *const libc::sigaction,
    old: *mut libc::sigaction,
) -> isize {
    let action = if new.is_null() {
        Action {
            handler: 0,
            flags: 0,
            restorer: 0,
            mask: 0,
        }
    } else {
        Action {
            handler: (*new).sa_sigaction,
            flags: (*new).sa_flags as u32 as u64 | SA_RESTORER,
            restorer: crate::arch::restore_rt as *const () as usize,
            mask: *(&raw const (*new).sa_mask).cast(),
        }
    };
    let mut was = Action {
        handler: 0,
        flags: 0,
        restorer: 0,
        mask: 0,
    };
    let r = sys!(
        libc::SYS_rt_sigaction,
        sig,
        if new.is_null() {
            null()
        } else {
            &raw const action
        },
        &raw mut was,
        8
    );
    if r == 0 && !old.is_null() {
        sigemptyset(&raw mut (*old).sa_mask);
        *word(&raw mut (*old).sa_mask) = was.mask;
        (*old).sa_sigaction = was.handler;
        (*old).sa_flags = was.flags as c_int;
        (*old).sa_restorer = None;
    }
    r
}

#[no_mangle]
pub unsafe extern "C" fn sigaction(
    sig: c_int,
    new: *const libc::sigaction,
    old: *mut libc::sigaction,
) -> c_int {
    if sig == 32 || sig == 33 {
        return fail(EINVAL);
    }
    check(set_action(sig, new, old)) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn signal(sig: c_int, handler: usize) -> usize {
    let mut a: libc::sigaction = core::mem::zeroed();
    a.sa_sigaction = handler;
    a.sa_flags = libc::SA_RESTART;
    *word(&raw mut a.sa_mask) = if (1..=64).contains(&sig) {
        1 << (sig - 1)
    } else {
        0
    };
    let mut old: libc::sigaction = core::mem::zeroed();
    if sigaction(sig, &raw const a, &raw mut old) < 0 {
        libc::SIG_ERR
    } else {
        old.sa_sigaction
    }
}

#[no_mangle]
pub unsafe extern "C" fn sigemptyset(set: *mut sigset_t) -> c_int {
    crate::mem::memset(set.cast(), 0, size_of::<sigset_t>());
    0
}

#[no_mangle]
pub unsafe extern "C" fn sigfillset(set: *mut sigset_t) -> c_int {
    crate::mem::memset(set.cast(), 0xff, size_of::<sigset_t>());
    *word(set) = !RESERVED;
    0
}

fn bit(sig: c_int) -> Option<u64> {
    if (1..=64).contains(&sig) {
        Some(1 << (sig - 1))
    } else {
        None
    }
}

#[no_mangle]
pub unsafe extern "C" fn sigaddset(set: *mut sigset_t, sig: c_int) -> c_int {
    match bit(sig) {
        Some(b) if b & RESERVED == 0 => {
            *word(set) |= b;
            0
        }
        _ => fail(EINVAL),
    }
}

#[no_mangle]
pub unsafe extern "C" fn sigdelset(set: *mut sigset_t, sig: c_int) -> c_int {
    match bit(sig) {
        Some(b) if b & RESERVED == 0 => {
            *word(set) &= !b;
            0
        }
        _ => fail(EINVAL),
    }
}

#[no_mangle]
pub unsafe extern "C" fn sigismember(set: *const sigset_t, sig: c_int) -> c_int {
    match bit(sig) {
        Some(b) => c_int::from(*set.cast::<u64>() & b != 0),
        None => fail(EINVAL),
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_sigmask(
    how: c_int,
    new: *const sigset_t,
    old: *mut sigset_t,
) -> c_int {
    let mut set = 0_u64;
    let p = if new.is_null() {
        null()
    } else {
        set = *new.cast::<u64>() & !RESERVED;
        &raw const set
    };
    let mut was = 0_u64;
    let r = sys!(libc::SYS_rt_sigprocmask, how, p, &raw mut was, 8);
    if r == 0 && !old.is_null() {
        sigemptyset(old);
        *word(old) = was;
    }
    let _ = set;
    -r as c_int
}

#[no_mangle]
pub unsafe extern "C" fn sigprocmask(
    how: c_int,
    new: *const sigset_t,
    old: *mut sigset_t,
) -> c_int {
    match pthread_sigmask(how, new, old) {
        0 => 0,
        e => fail(e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn sigtimedwait(
    set: *const sigset_t,
    info: *mut siginfo_t,
    t: *const timespec,
) -> c_int {
    let mut i: siginfo_t = core::mem::zeroed();
    let r = check(sys!(libc::SYS_rt_sigtimedwait, set, &raw mut i, t, 8)) as c_int;
    if r >= 0 && !info.is_null() {
        // raise() uses tgkill(), and nobody shall see that.
        if i.si_code == libc::SI_TKILL {
            i.si_code = libc::SI_USER;
        }
        *info = i;
    }
    r
}

#[no_mangle]
pub unsafe extern "C" fn sigwaitinfo(set: *const sigset_t, info: *mut siginfo_t) -> c_int {
    sigtimedwait(set, info, null())
}

#[no_mangle]
pub unsafe extern "C" fn sigwait(set: *const sigset_t, sig: *mut c_int) -> c_int {
    loop {
        let r = sigwaitinfo(set, null_mut());
        if r >= 0 {
            *sig = r;
            return 0;
        }
        if crate::errno::get() != libc::EINTR {
            return crate::errno::get();
        }
    }
}

/// `siginfo_t` as sigqueue(3) fills it in.
#[repr(C)]
struct Queued {
    signo: c_int,
    errno: c_int,
    code: c_int,
    pad: c_int,
    pid: pid_t,
    uid: u32,
    value: *mut c_void,
    rest: [u64; 12],
}

const _: () = assert!(
    size_of::<Queued>() == size_of::<siginfo_t>(),
    "it has to fit"
);

#[no_mangle]
pub unsafe extern "C" fn sigqueue(pid: pid_t, sig: c_int, value: sigval) -> c_int {
    let info = queued(sig, value);
    check(sys!(libc::SYS_rt_sigqueueinfo, pid, sig, &raw const info)) as c_int
}

unsafe fn queued(sig: c_int, value: sigval) -> Queued {
    Queued {
        signo: sig,
        errno: 0,
        code: libc::SI_QUEUE,
        pad: 0,
        pid: sys!(libc::SYS_getpid) as pid_t,
        uid: sys!(libc::SYS_getuid) as u32,
        value: value.sival_ptr,
        rest: [0; 12],
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_sigqueue(
    thread: libc::pthread_t,
    sig: c_int,
    value: sigval,
) -> c_int {
    let info = queued(sig, value);
    let Some(tid) = crate::thread::tid_of(thread) else {
        return libc::ESRCH;
    };
    -sys!(
        libc::SYS_rt_tgsigqueueinfo,
        info.pid,
        tid,
        sig,
        &raw const info
    ) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn raise(sig: c_int) -> c_int {
    check(sys!(
        libc::SYS_tgkill,
        sys!(libc::SYS_getpid),
        sys!(libc::SYS_gettid),
        sig
    )) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn killpg(group: pid_t, sig: c_int) -> c_int {
    if group < 0 {
        return fail(EINVAL);
    }
    check(sys!(libc::SYS_kill, -group, sig)) as c_int
}
