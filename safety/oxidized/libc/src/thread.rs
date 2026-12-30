//! Threads, and what each has of its own.
use crate::arch::{thread_pointer, unmap_and_exit};
use crate::mem::{memcpy, memset};
use crate::start::random;
use crate::sync::Lock;
use crate::util::sys;
use core::cell::{Cell, UnsafeCell};
use core::ffi::{c_char, c_int, c_void, CStr};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use libc::{pthread_attr_t, pthread_key_t, pthread_t, Elf64_Phdr, EAGAIN, EINVAL, ESRCH};

const PAGE: usize = 4096;
/// PTHREAD_KEYS_MAX, as in glibc. The first ones have a place in each thread, and the others get one when they are used.
pub const KEYS: usize = 1024;
/// What `pthread_create()` gives without other instructions, as glibc does with the usual limit.
const DEFAULT_STACK: usize = 8 << 20;

/// What the register FS points to. Compiled code knows the words up to `guard`, and that the thread's variables are in front of it.
#[repr(C, align(64))]
pub struct Tcb {
    me: *mut Tcb,
    _dtv: usize,
    _self: *mut Tcb,
    _unused: [usize; 2],
    canary: u64,
    guard: u64,
    /// 0 when it has ended, which is the kernel's work.
    tid: AtomicU32,
    state: AtomicU32,
    map: *mut u8,
    map_len: usize,
    guard_len: usize,
    stack: *mut u8,
    stack_len: usize,
    start: Option<extern "C" fn(*mut c_void) -> *mut c_void>,
    value: *mut c_void,
    near: [Value; NEAR],
    far: *mut Value,
}

const JOINABLE: u32 = 0;
const DETACHED: u32 = 1;
const ENDED: u32 = 2;

/// The program's initial thread variables: where, how many bytes, how many with zeros, and at a multiple of what.
#[derive(Clone, Copy)]
struct Template {
    from: *const u8,
    len: usize,
    size: usize,
    align: usize,
}

struct Main(UnsafeCell<Template>, UnsafeCell<[u8; 4096]>);
// SAFETY: written once, before there is a second thread.
unsafe impl Sync for Main {}
static MAIN: Main = Main(
    UnsafeCell::new(Template {
        from: null_mut(),
        len: 0,
        size: 0,
        align: 1,
    }),
    UnsafeCell::new([0; 4096]),
);

static THREADS: AtomicUsize = AtomicUsize::new(1);

#[inline]
pub fn count() -> usize {
    THREADS.load(Ordering::Acquire)
}

pub fn tid() -> u32 {
    // SAFETY: it is there as long as the thread.
    unsafe { (*thread_pointer()).tid.load(Ordering::Relaxed) }
}

impl Template {
    /// How much a thread needs, with some for the alignment.
    fn room(self) -> usize {
        self.size.next_multiple_of(self.align)
            + self.align.max(align_of::<Tcb>())
            + size_of::<Tcb>()
    }

    /// Sets up `room` bytes of zeros that end at `end`.
    unsafe fn set_up(self, end: *mut u8) -> *mut Tcb {
        let align = self.align.max(align_of::<Tcb>());
        let t = ((end as usize - size_of::<Tcb>()) & !(align - 1)) as *mut Tcb;
        memcpy(
            t.cast::<u8>()
                .sub(self.size.next_multiple_of(self.align))
                .cast(),
            self.from.cast(),
            self.len,
        );
        (*t).me = t;
        (*t)._self = t;
        // With a zero in it, which a string that is too long cannot write.
        (*t).canary = random(0) & !0xff;
        (*t).guard = random(1);
        t
    }
}

pub unsafe fn start_main(tls: Option<&Elf64_Phdr>, base: usize) {
    let template = tls.map_or(
        Template {
            from: null_mut(),
            len: 0,
            size: 0,
            align: 1,
        },
        |h| Template {
            from: (base + h.p_vaddr as usize) as *const u8,
            len: h.p_filesz as usize,
            size: h.p_memsz as usize,
            align: (h.p_align as usize).max(1),
        },
    );
    *MAIN.0.get() = template;
    let room = template.room();
    let end = if room <= size_of_val(&MAIN.1) {
        MAIN.1.get().cast::<u8>().add(size_of_val(&MAIN.1))
    } else {
        let p = sys!(
            libc::SYS_mmap,
            0,
            room,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1_i32,
            0
        );
        if p < 0 && p > -4096 {
            crate::arch::trap();
        }
        (p as *mut u8).add(room)
    };
    let t = template.set_up(end);
    if !crate::arch::set_thread_pointer(t) {
        crate::arch::trap();
    }
    (*t).tid.store(
        sys!(libc::SYS_set_tid_address, &raw const (*t).tid) as u32,
        Ordering::Relaxed,
    );
}

/// In a child of fork() there is only this thread.
pub unsafe fn start_child() {
    let t = thread_pointer();
    (*t).tid.store(
        sys!(libc::SYS_set_tid_address, &raw const (*t).tid) as u32,
        Ordering::Relaxed,
    );
    THREADS.store(1, Ordering::Release);
}

/// `pthread_attr_t`
#[repr(C)]
struct Attr {
    detached: c_int,
    guard: usize,
    stack: *mut u8,
    size: usize,
}

const _: () = assert!(
    size_of::<Attr>() <= size_of::<pthread_attr_t>(),
    "it has to fit"
);

unsafe fn attr<'a>(a: *const pthread_attr_t) -> &'a mut Attr {
    &mut *a.cast_mut().cast()
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_init(a: *mut pthread_attr_t) -> c_int {
    memset(a.cast(), 0, size_of::<pthread_attr_t>());
    *attr(a) = Attr {
        detached: 0,
        guard: PAGE,
        stack: null_mut(),
        size: DEFAULT_STACK,
    };
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_destroy(_a: *mut pthread_attr_t) -> c_int {
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setstacksize(a: *mut pthread_attr_t, size: usize) -> c_int {
    if size < libc::PTHREAD_STACK_MIN {
        return EINVAL;
    }
    attr(a).size = size;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_getstacksize(
    a: *const pthread_attr_t,
    size: *mut usize,
) -> c_int {
    *size = attr(a).size;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setguardsize(a: *mut pthread_attr_t, size: usize) -> c_int {
    attr(a).guard = size;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_getguardsize(
    a: *const pthread_attr_t,
    size: *mut usize,
) -> c_int {
    *size = attr(a).guard;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_getstack(
    a: *const pthread_attr_t,
    stack: *mut *mut c_void,
    size: *mut usize,
) -> c_int {
    *stack = attr(a).stack.cast();
    *size = attr(a).size;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_attr_setdetachstate(
    a: *mut pthread_attr_t,
    state: c_int,
) -> c_int {
    if !matches!(
        state,
        libc::PTHREAD_CREATE_JOINABLE | libc::PTHREAD_CREATE_DETACHED
    ) {
        return EINVAL;
    }
    attr(a).detached = state;
    0
}

/// For the first thread that is what its stack may become. The kernel lets it grow up to the limit.
#[no_mangle]
pub unsafe extern "C" fn pthread_getattr_np(thread: pthread_t, a: *mut pthread_attr_t) -> c_int {
    pthread_attr_init(a);
    let t = thread as *mut Tcb;
    if (*t).stack.is_null() {
        // The name of the program is the last thing on it.
        let name = crate::start::aux(libc::AT_EXECFN) as *const c_char;
        let top = (name as usize + CStr::from_ptr(name).count_bytes() + 1).next_multiple_of(PAGE);
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        sys!(
            libc::SYS_prlimit64,
            0,
            libc::RLIMIT_STACK,
            0,
            &raw mut limit
        );
        let size = if limit.rlim_cur == 0 || limit.rlim_cur > 1 << 32 {
            DEFAULT_STACK
        } else {
            limit.rlim_cur as usize & !(PAGE - 1)
        };
        *attr(a) = Attr {
            detached: 0,
            guard: 0,
            stack: (top - size) as *mut u8,
            size,
        };
    } else {
        let detached = c_int::from((*t).state.load(Ordering::Relaxed) == DETACHED);
        *attr(a) = Attr {
            detached,
            guard: (*t).guard_len,
            stack: (*t).stack,
            size: (*t).stack_len,
        };
    }
    0
}

#[no_mangle]
pub extern "C" fn pthread_self() -> pthread_t {
    thread_pointer() as pthread_t
}

#[no_mangle]
pub extern "C" fn pthread_equal(a: pthread_t, b: pthread_t) -> c_int {
    c_int::from(a == b)
}

unsafe extern "C" fn thread_main(t: *mut c_void) -> c_int {
    let t = t.cast::<Tcb>();
    if let Some(f) = (*t).start {
        (*t).value = f((*t).value);
    }
    end()
}

#[no_mangle]
pub unsafe extern "C" fn pthread_create(
    thread: *mut pthread_t,
    a: *const pthread_attr_t,
    f: extern "C" fn(*mut c_void) -> *mut c_void,
    arg: *mut c_void,
) -> c_int {
    let (detached, guard, size) = if a.is_null() {
        (0, PAGE, DEFAULT_STACK)
    } else {
        (attr(a).detached, attr(a).guard, attr(a).size)
    };
    let template = *MAIN.0.get();
    let guard = guard.next_multiple_of(PAGE);
    let len = (guard + size + template.room()).next_multiple_of(PAGE);
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK | libc::MAP_NORESERVE;
    let map = sys!(
        libc::SYS_mmap,
        0,
        len,
        libc::PROT_READ | libc::PROT_WRITE,
        flags,
        -1_i32,
        0
    );
    if map < 0 && map > -4096 {
        return EAGAIN;
    }
    let map = map as *mut u8;
    if guard > 0 && sys!(libc::SYS_mprotect, map, guard, libc::PROT_NONE) != 0 {
        sys!(libc::SYS_munmap, map, len);
        return EAGAIN;
    }
    let t = template.set_up(map.add(len));
    (*t).state = AtomicU32::new(if detached == 0 { JOINABLE } else { DETACHED });
    (*t).map = map;
    (*t).map_len = len;
    (*t).guard_len = guard;
    (*t).stack = map.add(guard);
    (*t).stack_len = size;
    (*t).start = Some(f);
    (*t).value = arg;
    let top = (t as usize - template.size.next_multiple_of(template.align)) & !15;
    let flags = libc::CLONE_VM
        | libc::CLONE_FS
        | libc::CLONE_FILES
        | libc::CLONE_SIGHAND
        | libc::CLONE_THREAD
        | libc::CLONE_SYSVSEM
        | libc::CLONE_SETTLS
        | libc::CLONE_PARENT_SETTID
        | libc::CLONE_CHILD_CLEARTID;
    let tid = (&raw const (*t).tid).cast_mut().cast();
    // From now on whoever wants memory takes the lock.
    THREADS.fetch_add(1, Ordering::AcqRel);
    // Not clone3(), which the filter for system calls of a service refuses with RestrictNamespaces=.
    let r = crate::arch::clone(
        thread_main,
        top as *mut c_void,
        flags as usize,
        t.cast(),
        tid,
        t.cast(),
        tid,
    );
    if r < 0 {
        THREADS.fetch_sub(1, Ordering::AcqRel);
        sys!(libc::SYS_munmap, map, len);
        return EAGAIN;
    }
    *thread = t as pthread_t;
    0
}

unsafe fn end() -> ! {
    let t = thread_pointer();
    run_destructors();
    run_keys();
    if (*t).map.is_null() {
        // The first thread. Its stack stays, and the process ends with the last one.
        if count() == 1 {
            crate::start::exit(0);
        }
        THREADS.fetch_sub(1, Ordering::AcqRel);
        sys!(libc::SYS_exit, 0);
    }
    // No handler may run while the stack goes away.
    let all = !0_u64;
    sys!(
        libc::SYS_rt_sigprocmask,
        libc::SIG_BLOCK,
        &raw const all,
        0,
        8
    );
    if (*t)
        .state
        .compare_exchange(JOINABLE, ENDED, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        THREADS.fetch_sub(1, Ordering::AcqRel);
        sys!(libc::SYS_exit, 0);
    }
    // Or else the kernel would write into memory that is somebody else's by then.
    sys!(libc::SYS_set_tid_address, 0);
    let (map, len) = ((*t).map, (*t).map_len);
    THREADS.fetch_sub(1, Ordering::AcqRel);
    unmap_and_exit(map.cast(), len)
}

#[no_mangle]
pub unsafe extern "C" fn pthread_exit(value: *mut c_void) -> ! {
    (*thread_pointer()).value = value;
    end()
}

#[no_mangle]
pub unsafe extern "C" fn pthread_join(thread: pthread_t, value: *mut *mut c_void) -> c_int {
    let t = thread as *mut Tcb;
    if t == thread_pointer() {
        return libc::EDEADLK;
    }
    // Only as long as it runs. After that there is nothing left to ask, and such a call is a mistake anyway.
    if (*t).state.load(Ordering::Acquire) == DETACHED {
        return EINVAL;
    }
    loop {
        let tid = (*t).tid.load(Ordering::Acquire);
        if tid == 0 {
            break;
        }
        // The kernel does not know that the word is private when it wakes us.
        sys!(
            libc::SYS_futex,
            &raw const (*t).tid,
            libc::FUTEX_WAIT,
            tid,
            0
        );
    }
    if !value.is_null() {
        *value = (*t).value;
    }
    sys!(libc::SYS_munmap, (*t).map, (*t).map_len);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_detach(thread: pthread_t) -> c_int {
    let t = thread as *mut Tcb;
    match (*t)
        .state
        .compare_exchange(JOINABLE, DETACHED, Ordering::AcqRel, Ordering::Acquire)
    {
        Ok(_) => 0,
        Err(ENDED) => pthread_join(thread, null_mut()),
        Err(_) => EINVAL,
    }
}

/// `None` if it has ended.
pub unsafe fn tid_of(thread: pthread_t) -> Option<u32> {
    match (*(thread as *const Tcb)).tid.load(Ordering::Relaxed) {
        0 => None,
        tid => Some(tid),
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_kill(thread: pthread_t, sig: c_int) -> c_int {
    let Some(tid) = tid_of(thread) else {
        return ESRCH;
    };
    -sys!(libc::SYS_tgkill, sys!(libc::SYS_getpid), tid, sig) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn pthread_setname_np(thread: pthread_t, name: *const c_char) -> c_int {
    let name = CStr::from_ptr(name);
    if name.count_bytes() > 15 {
        return libc::ERANGE;
    }
    if thread == pthread_self() {
        return -sys!(libc::SYS_prctl, libc::PR_SET_NAME, name.as_ptr(), 0, 0, 0) as c_int;
    }
    let mut path = crate::util::Line::new();
    let _ = core::fmt::write(
        &mut path,
        format_args!(
            "/proc/self/task/{}/comm",
            (*(thread as *const Tcb)).tid.load(Ordering::Relaxed)
        ),
    );
    let fd = sys!(
        libc::SYS_openat,
        libc::AT_FDCWD,
        path.as_ptr(),
        libc::O_WRONLY | libc::O_CLOEXEC,
        0
    );
    if fd < 0 {
        return -fd as c_int;
    }
    let r = sys!(libc::SYS_write, fd, name.as_ptr(), name.count_bytes());
    sys!(libc::SYS_close, fd);
    if r < 0 {
        -r as c_int
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_getname_np(
    thread: pthread_t,
    out: *mut c_char,
    size: usize,
) -> c_int {
    if size < 16 {
        return libc::ERANGE;
    }
    let Some(tid) = tid_of(thread) else {
        return ESRCH;
    };
    let mut path = crate::util::Line::new();
    let _ = core::fmt::write(&mut path, format_args!("/proc/self/task/{tid}/comm"));
    let Some(file) = crate::util::File::read(path.as_ptr(), 64) else {
        return libc::ENOENT;
    };
    // With a newline behind it.
    let name = file.as_bytes();
    let n = name.len().saturating_sub(1).min(15);
    memcpy(out.cast(), name.as_ptr().cast(), n);
    *out.add(n) = 0;
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_getcpuclockid(
    thread: pthread_t,
    clock: *mut libc::clockid_t,
) -> c_int {
    let Some(tid) = tid_of(thread) else {
        return ESRCH;
    };
    // CPUCLOCK_SCHED | CPUCLOCK_PERTHREAD_MASK
    *clock = (!(tid as c_int) << 3) | 6;
    0
}

type Destructor = Option<unsafe extern "C" fn(*mut c_void)>;

/// A key is there if its number is odd. The number goes up when it comes and when it goes, so what threads still have for the last one that was here
/// does not count for the next.
struct Key {
    number: AtomicUsize,
    destructor: UnsafeCell<Destructor>,
}
struct Keys([Key; KEYS], Lock);
// SAFETY: destructors are only used with the lock.
unsafe impl Sync for Keys {}
static KEY: Keys = Keys(
    [const {
        Key {
            number: AtomicUsize::new(0),
            destructor: UnsafeCell::new(None),
        }
    }; KEYS],
    Lock::new(),
);

/// What a thread has for a key.
#[derive(Clone, Copy)]
struct Value {
    number: usize,
    value: *mut c_void,
}

/// How often destructors run that leave something behind again: PTHREAD_DESTRUCTOR_ITERATIONS.
pub const ITERATIONS: usize = 4;
const NEAR: usize = 32;
const FAR: usize = KEYS - NEAR;

/// `None` if there is no such key. The place is null if the thread has no memory for this one yet.
unsafe fn find(key: pthread_key_t) -> Option<(usize, *mut Value)> {
    let key = key as usize;
    let number = KEY.0.get(key)?.number.load(Ordering::Acquire);
    let t = thread_pointer();
    let place = if key < NEAR {
        &raw mut (*t).near[key]
    } else if (*t).far.is_null() {
        null_mut()
    } else {
        (*t).far.add(key - NEAR)
    };
    (number % 2 == 1).then_some((number, place))
}

#[no_mangle]
pub unsafe extern "C" fn pthread_key_create(key: *mut pthread_key_t, f: Destructor) -> c_int {
    KEY.1.lock();
    let free = |k: &Key| k.number.load(Ordering::Relaxed) % 2 == 0;
    let r = match KEY.0.iter().position(free) {
        Some(i) => {
            *KEY.0[i].destructor.get() = f;
            KEY.0[i].number.fetch_add(1, Ordering::Release);
            *key = i as pthread_key_t;
            0
        }
        None => EAGAIN,
    };
    KEY.1.unlock();
    r
}

#[no_mangle]
pub unsafe extern "C" fn pthread_key_delete(key: pthread_key_t) -> c_int {
    KEY.1.lock();
    let is_there = find(key).is_some();
    if is_there {
        KEY.0[key as usize].number.fetch_add(1, Ordering::Release);
    }
    KEY.1.unlock();
    if is_there {
        0
    } else {
        EINVAL
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_setspecific(key: pthread_key_t, value: *const c_void) -> c_int {
    let Some((number, mut place)) = find(key) else {
        return EINVAL;
    };
    if place.is_null() {
        if value.is_null() {
            return 0;
        }
        let far = crate::malloc::calloc(FAR, size_of::<Value>()).cast::<Value>();
        if far.is_null() {
            return libc::ENOMEM;
        }
        (*thread_pointer()).far = far;
        place = far.add(key as usize - NEAR);
    }
    *place = Value {
        number,
        value: value.cast_mut(),
    };
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_getspecific(key: pthread_key_t) -> *mut c_void {
    match find(key) {
        Some((number, place)) if !place.is_null() && (*place).number == number => (*place).value,
        _ => null_mut(),
    }
}

unsafe fn run_keys() {
    let t = thread_pointer();
    for _ in 0..ITERATIONS {
        let mut again = false;
        let last = if (*t).far.is_null() { NEAR } else { KEYS };
        for (i, key) in KEY.0.iter().enumerate().take(last) {
            let Some((number, place)) = find(i as pthread_key_t) else {
                continue;
            };
            let Value {
                number: then,
                value,
            } = *place;
            if value.is_null() || then != number {
                continue;
            }
            (*place).value = null_mut();
            KEY.1.lock();
            let f = *key.destructor.get();
            KEY.1.unlock();
            if let Some(f) = f {
                f(value);
                again = true;
            }
        }
        if !again {
            break;
        }
    }
    crate::malloc::free(core::mem::replace(&mut (*t).far, null_mut()).cast());
}

/// Destructors of thread variables, the last one first.
struct Node {
    f: unsafe extern "C" fn(*mut c_void),
    object: *mut c_void,
    next: *mut Node,
}

#[thread_local]
static DESTRUCTORS: Cell<*mut Node> = Cell::new(null_mut());

#[no_mangle]
pub unsafe extern "C" fn __cxa_thread_atexit_impl(
    f: unsafe extern "C" fn(*mut c_void),
    object: *mut c_void,
    _dso: *mut c_void,
) -> c_int {
    let node = crate::malloc::malloc(size_of::<Node>()).cast::<Node>();
    if node.is_null() {
        return -1;
    }
    *node = Node {
        f,
        object,
        next: DESTRUCTORS.get(),
    };
    DESTRUCTORS.set(node);
    0
}

pub unsafe fn run_destructors() {
    loop {
        let node = DESTRUCTORS.get();
        if node.is_null() {
            return;
        }
        let Node { f, object, next } = node.read();
        DESTRUCTORS.set(next);
        crate::malloc::free(node.cast());
        f(object);
    }
}
