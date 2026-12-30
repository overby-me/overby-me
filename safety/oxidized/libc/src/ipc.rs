//! Message queues, semaphores and shared memory of System V and POSIX, timers with signals, and the system's log.
use crate::errno::{check, fail};
use crate::util::{sys, Line};
use core::ffi::{c_char, c_int, c_long, c_uint, c_void, VaList};
use core::sync::atomic::{AtomicI32, AtomicPtr, Ordering};
use libc::{mode_t, mq_attr, mqd_t, timespec, EINVAL};

macro_rules! calls {
    ($($name:ident($($a:ident: $t:ty),*) -> $r:ty = $n:ident($($v:expr),*);)*) => {$(
        #[no_mangle]
        pub unsafe extern "C" fn $name($($a: $t),*) -> $r {
            check(sys!(libc::$n $(, $v)*)) as $r
        }
    )*};
}

calls! {
    semget(key: c_int, n: c_int, flags: c_int) -> c_int = SYS_semget(key, n, flags);
    semop(id: c_int, ops: *mut c_void, n: usize) -> c_int = SYS_semtimedop(id, ops, n, 0);
    semtimedop(id: c_int, ops: *mut c_void, n: usize, t: *const timespec) -> c_int = SYS_semtimedop(id, ops, n, t);
    semctl(id: c_int, n: c_int, cmd: c_int, arg: usize) -> c_int = SYS_semctl(id, n, cmd, arg);
    shmget(key: c_int, n: usize, flags: c_int) -> c_int = SYS_shmget(key, n, flags);
    shmat(id: c_int, at: *const c_void, flags: c_int) -> *mut c_void = SYS_shmat(id, at, flags);
    shmdt(at: *const c_void) -> c_int = SYS_shmdt(at);
    shmctl(id: c_int, cmd: c_int, buf: *mut c_void) -> c_int = SYS_shmctl(id, cmd, buf);
    msgget(key: c_int, flags: c_int) -> c_int = SYS_msgget(key, flags);
    msgctl(id: c_int, cmd: c_int, buf: *mut c_void) -> c_int = SYS_msgctl(id, cmd, buf);
    mq_getattr(q: mqd_t, a: *mut mq_attr) -> c_int = SYS_mq_getsetattr(q, 0, a);
    mq_setattr(q: mqd_t, new: *const mq_attr, old: *mut mq_attr) -> c_int = SYS_mq_getsetattr(q, new, old);
    mq_send(q: mqd_t, p: *const c_char, n: usize, prio: c_uint) -> c_int = SYS_mq_timedsend(q, p, n, prio, 0);
    mq_receive(q: mqd_t, p: *mut c_char, n: usize, prio: *mut c_uint) -> isize = SYS_mq_timedreceive(q, p, n, prio, 0);
    mq_close(q: mqd_t) -> c_int = SYS_close(q);
    timer_delete(t: usize) -> c_int = SYS_timer_delete(t as c_int);
    timer_settime(t: usize, flags: c_int, new: *const libc::itimerspec, old: *mut libc::itimerspec) -> c_int
        = SYS_timer_settime(t as c_int, flags, new, old);
    timer_gettime(t: usize, now: *mut libc::itimerspec) -> c_int = SYS_timer_gettime(t as c_int, now);
    timer_getoverrun(t: usize) -> c_int = SYS_timer_getoverrun(t as c_int);
}

/// The kernel wants the name without the slash.
#[no_mangle]
pub unsafe extern "C" fn mq_open(
    name: *const c_char,
    flags: c_int,
    mode: mode_t,
    a: *mut mq_attr,
) -> mqd_t {
    if *name as u8 != b'/' {
        return fail(EINVAL);
    }
    let (mode, a) = if flags & libc::O_CREAT == 0 {
        (0, core::ptr::null_mut())
    } else {
        (mode, a)
    };
    check(sys!(libc::SYS_mq_open, name.add(1), flags, mode, a)) as mqd_t
}

#[no_mangle]
pub unsafe extern "C" fn mq_unlink(name: *const c_char) -> c_int {
    if *name as u8 != b'/' {
        return fail(EINVAL);
    }
    let r = sys!(libc::SYS_mq_unlink, name.add(1));
    check(if r == -(libc::EPERM as isize) {
        -(libc::EACCES as isize)
    } else {
        r
    }) as c_int
}

/// Without `SIGEV_THREAD`, for which a thread would have to wait.
#[no_mangle]
pub unsafe extern "C" fn timer_create(
    clock: libc::clockid_t,
    event: *mut libc::sigevent,
    t: *mut usize,
) -> c_int {
    if !event.is_null() && (*event).sigev_notify == 2 {
        return fail(libc::ENOTSUP);
    }
    let mut id: c_int = 0;
    let r = check(sys!(libc::SYS_timer_create, clock, event, &raw mut id)) as c_int;
    if r == 0 {
        *t = id as usize;
    }
    r
}

static LOG: AtomicI32 = AtomicI32::new(-1);
static MASK: AtomicI32 = AtomicI32::new(0xff);
static FACILITY: AtomicI32 = AtomicI32::new(libc::LOG_USER);
static OPTIONS: AtomicI32 = AtomicI32::new(0);
static IDENT: AtomicPtr<c_char> = AtomicPtr::new(core::ptr::null_mut());

#[no_mangle]
pub unsafe extern "C" fn openlog(ident: *const c_char, options: c_int, facility: c_int) {
    IDENT.store(ident.cast_mut(), Ordering::Relaxed);
    OPTIONS.store(options, Ordering::Relaxed);
    if facility != 0 {
        FACILITY.store(facility, Ordering::Relaxed);
    }
}

#[no_mangle]
pub unsafe extern "C" fn closelog() {
    let fd = LOG.swap(-1, Ordering::AcqRel);
    if fd >= 0 {
        crate::calls::close(fd);
    }
    IDENT.store(core::ptr::null_mut(), Ordering::Relaxed);
}

#[no_mangle]
pub extern "C" fn setlogmask(mask: c_int) -> c_int {
    if mask == 0 {
        MASK.load(Ordering::Relaxed)
    } else {
        MASK.swap(mask, Ordering::Relaxed)
    }
}

unsafe fn send(line: &[u8]) -> bool {
    let fd = LOG.load(Ordering::Acquire);
    fd >= 0
        && sys!(
            libc::SYS_sendto,
            fd,
            line.as_ptr(),
            line.len(),
            libc::MSG_NOSIGNAL,
            0,
            0
        ) == line.len() as isize
}

/// `<30>Jan  1 00:00:00 name[pid]: text`, cut off after 511 bytes.
#[no_mangle]
pub unsafe extern "C" fn vsyslog(priority: c_int, format: *const c_char, args: VaList<'_>) {
    let before = crate::errno::get();
    if MASK.load(Ordering::Relaxed) & (1 << (priority & 7)) == 0 {
        return;
    }
    let priority = if priority & !7 == 0 {
        priority | FACILITY.load(Ordering::Relaxed)
    } else {
        priority
    };
    let mut line = Line::new();
    let _ = core::fmt::write(&mut line, format_args!("<{priority}>"));
    let mut now: libc::time_t = 0;
    let mut tm: libc::tm = core::mem::zeroed();
    crate::time::time(&raw mut now);
    crate::tz::localtime_r(&raw const now, &raw mut tm);
    line.len += crate::time::strftime(
        line.bytes.as_mut_ptr().add(line.len).cast(),
        32,
        c"%h %e %T ".as_ptr(),
        &raw const tm,
    );
    let ident = IDENT.load(Ordering::Relaxed);
    line.push(crate::util::bytes(if ident.is_null() {
        crate::env::program_invocation_short_name
    } else {
        ident
    }));
    if OPTIONS.load(Ordering::Relaxed) & libc::LOG_PID != 0 {
        let _ = core::fmt::write(&mut line, format_args!("[{}]", crate::calls::getpid()));
    }
    line.push(b": ");
    crate::errno::set(before);
    let room = line.bytes.len() - line.len;
    let n = crate::printf::vsnprintf(
        line.bytes.as_mut_ptr().add(line.len).cast(),
        room,
        format,
        args,
    );
    line.len += usize::try_from(n).unwrap_or(0).min(room - 1);
    if !send(line.as_bytes()) {
        let fd = sys!(
            libc::SYS_socket,
            libc::AF_UNIX,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            0
        ) as c_int;
        if fd >= 0 {
            let mut a: libc::sockaddr_un = core::mem::zeroed();
            a.sun_family = libc::AF_UNIX as u16;
            crate::mem::strcpy(a.sun_path.as_mut_ptr(), c"/dev/log".as_ptr());
            sys!(
                libc::SYS_connect,
                fd,
                &raw const a,
                size_of::<libc::sockaddr_un>()
            );
            let old = LOG.swap(fd, Ordering::AcqRel);
            if old >= 0 {
                crate::calls::close(old);
            }
            send(line.as_bytes());
        }
    }
    crate::errno::set(before);
}

#[no_mangle]
pub unsafe extern "C" fn syslog(priority: c_int, format: *const c_char, args: ...) {
    vsyslog(priority, format, args);
}

const _: () = assert!(size_of::<c_long>() == size_of::<usize>());
