//! Locks, for what is in here and for the mutexes, conditions and the like that C code uses. Rust's own do not need this library, only futex(2).
use crate::util::sys;
use core::ffi::{c_int, c_void};
use core::ptr::null;
use core::sync::atomic::{AtomicU32, Ordering};
use libc::{EBUSY, EDEADLK, EINVAL, EPERM, ETIMEDOUT};

/// Waits as long as the word is `value`, or until a time of the clock CLOCK_REALTIME or CLOCK_MONOTONIC.
pub unsafe fn wait(
    word: *const AtomicU32,
    value: u32,
    until: *const libc::timespec,
    realtime: bool,
) -> c_int {
    let op = libc::FUTEX_WAIT_BITSET
        | libc::FUTEX_PRIVATE_FLAG
        | if realtime {
            libc::FUTEX_CLOCK_REALTIME
        } else {
            0
        };
    -sys!(libc::SYS_futex, word, op, value, until, 0, !0_u32) as c_int
}

pub unsafe fn wake(word: *const AtomicU32, n: c_int) {
    sys!(
        libc::SYS_futex,
        word,
        libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG,
        n
    );
}

/// 0: free, 1: taken, 2: taken, and somebody may be waiting.
pub struct Lock(AtomicU32);

impl Lock {
    pub const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    #[inline]
    pub fn try_lock(&self) -> bool {
        self.0
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    #[inline]
    pub fn lock(&self) {
        if !self.try_lock() {
            self.lock_until(null(), false);
        }
    }

    /// 0, or why not.
    #[cold]
    fn lock_until(&self, until: *const libc::timespec, realtime: bool) -> c_int {
        for _ in 0..100 {
            if self.0.load(Ordering::Relaxed) == 0 && self.try_lock() {
                return 0;
            }
            crate::arch::pause();
        }
        while self.0.swap(2, Ordering::Acquire) != 0 {
            // SAFETY: the word is ours, and `until` is null or comes from a caller of pthread_mutex_timedlock().
            let e = unsafe { wait(&raw const self.0, 2, until, realtime) };
            if matches!(e, ETIMEDOUT | EINVAL) {
                return e;
            }
        }
        0
    }

    #[inline]
    pub fn unlock(&self) {
        if self.0.swap(0, Ordering::Release) == 2 {
            // SAFETY: the word is ours.
            unsafe { wake(&raw const self.0, 1) };
        }
    }
}

/// `pthread_mutex_t`, whose initializers are all zeros but for the kind.
#[repr(C)]
struct Mutex {
    lock: Lock,
    depth: u32,
    owner: AtomicU32,
    _users: u32,
    kind: c_int,
}

const RECURSIVE: c_int = libc::PTHREAD_MUTEX_RECURSIVE;
const NORMAL: c_int = libc::PTHREAD_MUTEX_NORMAL;

unsafe fn mutex<'a>(m: *mut libc::pthread_mutex_t) -> &'a mut Mutex {
    &mut *m.cast()
}

unsafe fn acquire(
    m: *mut libc::pthread_mutex_t,
    how: impl FnOnce(&Lock) -> Result<(), c_int>,
) -> c_int {
    let m = m.cast::<Mutex>();
    let me = crate::thread::tid();
    if (*m).kind != NORMAL && (*m).owner.load(Ordering::Relaxed) == me {
        if (*m).kind != RECURSIVE {
            return EDEADLK;
        }
        (*m).depth += 1;
        return 0;
    }
    if let Err(e) = how(&(*m).lock) {
        return e;
    }
    if (*m).kind != NORMAL {
        (*m).owner.store(me, Ordering::Relaxed);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_init(
    m: *mut libc::pthread_mutex_t,
    a: *const libc::pthread_mutexattr_t,
) -> c_int {
    crate::mem::memset(m.cast(), 0, size_of::<libc::pthread_mutex_t>());
    if !a.is_null() {
        mutex(m).kind = *a.cast::<c_int>();
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_destroy(m: *mut libc::pthread_mutex_t) -> c_int {
    if (*m.cast::<Mutex>()).lock.0.load(Ordering::Relaxed) == 0 {
        0
    } else {
        EBUSY
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_lock(m: *mut libc::pthread_mutex_t) -> c_int {
    acquire(m, |l| {
        l.lock();
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_trylock(m: *mut libc::pthread_mutex_t) -> c_int {
    match acquire(m, |l| if l.try_lock() { Ok(()) } else { Err(EBUSY) }) {
        EDEADLK => EBUSY,
        r => r,
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_timedlock(
    m: *mut libc::pthread_mutex_t,
    until: *const libc::timespec,
) -> c_int {
    acquire(m, |l| {
        if l.try_lock() {
            return Ok(());
        }
        match l.lock_until(until, true) {
            0 => Ok(()),
            e => Err(e),
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_unlock(m: *mut libc::pthread_mutex_t) -> c_int {
    let m = m.cast::<Mutex>();
    if (*m).kind != NORMAL {
        if (*m).owner.load(Ordering::Relaxed) != crate::thread::tid() {
            return EPERM;
        }
        if (*m).depth > 0 {
            (*m).depth -= 1;
            return 0;
        }
        (*m).owner.store(0, Ordering::Relaxed);
    }
    (*m).lock.unlock();
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_init(a: *mut libc::pthread_mutexattr_t) -> c_int {
    *a.cast::<c_int>() = NORMAL;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_destroy(_a: *mut libc::pthread_mutexattr_t) -> c_int {
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_settype(
    a: *mut libc::pthread_mutexattr_t,
    kind: c_int,
) -> c_int {
    if !(0..=3).contains(&kind) {
        return EINVAL;
    }
    // Adaptive ones differ in how long they spin.
    *a.cast::<c_int>() = if kind == 3 { NORMAL } else { kind };
    0
}

/// `pthread_cond_t`: a number that changes with each signal.
#[repr(C)]
struct Cond {
    sequence: AtomicU32,
    monotonic: u32,
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_init(
    c: *mut libc::pthread_cond_t,
    a: *const libc::pthread_condattr_t,
) -> c_int {
    crate::mem::memset(c.cast(), 0, size_of::<libc::pthread_cond_t>());
    if !a.is_null() {
        (*c.cast::<Cond>()).monotonic = u32::from(*a.cast::<c_int>() == libc::CLOCK_MONOTONIC);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_destroy(_c: *mut libc::pthread_cond_t) -> c_int {
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_condattr_init(a: *mut libc::pthread_condattr_t) -> c_int {
    *a.cast::<c_int>() = libc::CLOCK_REALTIME;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_condattr_destroy(_a: *mut libc::pthread_condattr_t) -> c_int {
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_condattr_setclock(
    a: *mut libc::pthread_condattr_t,
    clock: libc::clockid_t,
) -> c_int {
    if !matches!(clock, libc::CLOCK_REALTIME | libc::CLOCK_MONOTONIC) {
        return EINVAL;
    }
    *a.cast::<c_int>() = clock;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_timedwait(
    c: *mut libc::pthread_cond_t,
    m: *mut libc::pthread_mutex_t,
    until: *const libc::timespec,
) -> c_int {
    let c = c.cast::<Cond>();
    let now = (*c).sequence.load(Ordering::Relaxed);
    let r = pthread_mutex_unlock(m);
    if r != 0 {
        return r;
    }
    let r = wait(&raw const (*c).sequence, now, until, (*c).monotonic == 0);
    let e = pthread_mutex_lock(m);
    if e != 0 {
        return e;
    }
    // Waking up for no reason is allowed.
    if r == ETIMEDOUT || r == EINVAL {
        r
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_wait(
    c: *mut libc::pthread_cond_t,
    m: *mut libc::pthread_mutex_t,
) -> c_int {
    pthread_cond_timedwait(c, m, null())
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_signal(c: *mut libc::pthread_cond_t) -> c_int {
    let c = c.cast::<Cond>();
    (*c).sequence.fetch_add(1, Ordering::Relaxed);
    wake(&raw const (*c).sequence, 1);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_broadcast(c: *mut libc::pthread_cond_t) -> c_int {
    let c = c.cast::<Cond>();
    (*c).sequence.fetch_add(1, Ordering::Relaxed);
    wake(&raw const (*c).sequence, c_int::MAX);
    0
}

/// 0: not yet, 1: somebody is at it, 2: done.
#[no_mangle]
pub unsafe extern "C" fn pthread_once(
    once: *mut libc::pthread_once_t,
    f: extern "C" fn(),
) -> c_int {
    let word = &*once.cast::<AtomicU32>();
    loop {
        match word.compare_exchange(0, 1, Ordering::Acquire, Ordering::Acquire) {
            Ok(_) => {
                f();
                word.store(2, Ordering::Release);
                wake(word, c_int::MAX);
                return 0;
            }
            Err(2) => return 0,
            Err(_) => {
                wait(word, 1, null(), false);
            }
        }
    }
}

/// `pthread_rwlock_t`: the number of readers, or all ones for a writer. Writers do not get ahead of readers, as with glibc.
#[repr(C)]
struct RwLock {
    state: AtomicU32,
    /// The thread that writes, to tell it that it would wait for itself.
    writer: AtomicU32,
}

const WRITER: u32 = u32::MAX;

unsafe fn rw(l: *mut libc::pthread_rwlock_t, write: bool, block: bool) -> c_int {
    let RwLock { state, writer } = &*l.cast::<RwLock>();
    let mut now = state.load(Ordering::Relaxed);
    loop {
        if if write { now != 0 } else { now >= WRITER - 1 } {
            if !block {
                return EBUSY;
            }
            if now == WRITER && writer.load(Ordering::Relaxed) == crate::thread::tid() {
                return EDEADLK;
            }
            wait(state, now, null(), false);
            now = state.load(Ordering::Relaxed);
            continue;
        }
        match state.compare_exchange_weak(
            now,
            if write { WRITER } else { now + 1 },
            Ordering::Acquire,
            Ordering::Relaxed,
        ) {
            Ok(_) => {
                if write {
                    writer.store(crate::thread::tid(), Ordering::Relaxed);
                }
                return 0;
            }
            Err(n) => now = n,
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_init(
    l: *mut libc::pthread_rwlock_t,
    _a: *const libc::pthread_rwlockattr_t,
) -> c_int {
    crate::mem::memset(l.cast(), 0, size_of::<libc::pthread_rwlock_t>());
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_destroy(_l: *mut libc::pthread_rwlock_t) -> c_int {
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_rdlock(l: *mut libc::pthread_rwlock_t) -> c_int {
    rw(l, false, true)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_tryrdlock(l: *mut libc::pthread_rwlock_t) -> c_int {
    rw(l, false, false)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_wrlock(l: *mut libc::pthread_rwlock_t) -> c_int {
    rw(l, true, true)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_trywrlock(l: *mut libc::pthread_rwlock_t) -> c_int {
    rw(l, true, false)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_unlock(l: *mut libc::pthread_rwlock_t) -> c_int {
    let RwLock { state, writer } = &*l.cast::<RwLock>();
    if state.load(Ordering::Relaxed) == WRITER {
        writer.store(0, Ordering::Relaxed);
        state.store(0, Ordering::Release);
        wake(state, c_int::MAX);
    } else if state.fetch_sub(1, Ordering::Release) == 1 {
        wake(state, c_int::MAX);
    }
    0
}

/// What C code gets for `pthread_atfork()`: called around fork(), the first group in reverse.
#[derive(Clone, Copy)]
struct AtFork([Option<unsafe extern "C" fn()>; 3]);

struct Handlers(core::cell::UnsafeCell<([AtFork; 16], usize)>);
// SAFETY: only used with the lock.
unsafe impl Sync for Handlers {}

static AT_FORK: Handlers = Handlers(core::cell::UnsafeCell::new(([AtFork([None; 3]); 16], 0)));
static AT_FORK_LOCK: Lock = Lock::new();

type Hook = Option<unsafe extern "C" fn()>;

#[no_mangle]
pub unsafe extern "C" fn __register_atfork(
    before: Hook,
    parent: Hook,
    child: Hook,
    _object: *const c_void,
) -> c_int {
    AT_FORK_LOCK.lock();
    let all = &mut *AT_FORK.0.get();
    let r = if let Some(slot) = all.0.get_mut(all.1) {
        *slot = AtFork([before, parent, child]);
        all.1 += 1;
        0
    } else {
        libc::ENOMEM
    };
    AT_FORK_LOCK.unlock();
    r
}

#[no_mangle]
pub unsafe extern "C" fn pthread_atfork(before: Hook, parent: Hook, child: Hook) -> c_int {
    __register_atfork(before, parent, child, null())
}

/// `stage` is 0 before fork(), 1 after it in the parent, 2 in the child.
pub unsafe fn run_at_fork(stage: usize) {
    let all = &*AT_FORK.0.get();
    for i in 0..all.1 {
        let i = if stage == 0 { all.1 - 1 - i } else { i };
        if let Some(f) = all.0[i].0[stage] {
            f();
        }
    }
}
