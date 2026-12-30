//! posix_spawn() and its relatives of glibc: a child that shares our memory until it executes a program, while we wait.
use crate::errno::get;
use crate::util::sys;
use core::ffi::{c_char, c_int, c_short, c_void};
use core::ptr::{null, null_mut};
use libc::{pid_t, posix_spawn_file_actions_t, posix_spawnattr_t, sigset_t, EINVAL, ENOMEM};

const SET_CGROUP: c_int = 0x100;
const CLONE_PIDFD: usize = 0x1000;
const CLONE_INTO_CGROUP: u64 = 0x2_0000_0000;
const STACK: usize = 64 << 10;

/// `posix_spawnattr_t`
#[repr(C)]
struct Attr {
    flags: c_short,
    group: pid_t,
    default: sigset_t,
    mask: sigset_t,
    priority: c_int,
    policy: c_int,
    cgroup: c_int,
}

const _: () = assert!(
    size_of::<Attr>() <= size_of::<posix_spawnattr_t>(),
    "it has to fit"
);

unsafe fn attr<'a>(a: *const posix_spawnattr_t) -> &'a mut Attr {
    &mut *a.cast_mut().cast()
}

macro_rules! fields {
    ($($set:ident $get:ident $field:ident: $t:ty;)*) => {$(
        #[no_mangle]
        pub unsafe extern "C" fn $set(a: *mut posix_spawnattr_t, v: $t) -> c_int {
            attr(a).$field = v;
            0
        }

        #[no_mangle]
        pub unsafe extern "C" fn $get(a: *const posix_spawnattr_t, v: *mut $t) -> c_int {
            *v = attr(a).$field;
            0
        }
    )*};
}

fields! {
    posix_spawnattr_setflags posix_spawnattr_getflags flags: c_short;
    posix_spawnattr_setpgroup posix_spawnattr_getpgroup group: pid_t;
    posix_spawnattr_setschedpolicy posix_spawnattr_getschedpolicy policy: c_int;
    posix_spawnattr_setcgroup_np posix_spawnattr_getcgroup_np cgroup: c_int;
}

macro_rules! sets {
    ($($set:ident $get:ident $field:ident;)*) => {$(
        #[no_mangle]
        pub unsafe extern "C" fn $set(a: *mut posix_spawnattr_t, v: *const sigset_t) -> c_int {
            attr(a).$field = *v;
            0
        }

        #[no_mangle]
        pub unsafe extern "C" fn $get(a: *const posix_spawnattr_t, v: *mut sigset_t) -> c_int {
            *v = attr(a).$field;
            0
        }
    )*};
}

sets! {
    posix_spawnattr_setsigdefault posix_spawnattr_getsigdefault default;
    posix_spawnattr_setsigmask posix_spawnattr_getsigmask mask;
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawnattr_init(a: *mut posix_spawnattr_t) -> c_int {
    crate::mem::memset(a.cast(), 0, size_of::<posix_spawnattr_t>());
    0
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawnattr_destroy(_a: *mut posix_spawnattr_t) -> c_int {
    0
}

/// What the child does before it executes the program, in this order.
enum Action {
    Close(c_int),
    Dup(c_int, c_int),
    Chdir(*mut c_char),
    Fchdir(c_int),
    Open(c_int, *mut c_char, c_int, libc::mode_t),
}

/// `posix_spawn_file_actions_t`
#[repr(C)]
struct Actions {
    room: c_int,
    used: c_int,
    list: *mut Action,
}

unsafe fn add(a: *mut posix_spawn_file_actions_t, action: Action) -> c_int {
    let a = &mut *a.cast::<Actions>();
    if a.used == a.room {
        let room = a.room + 8;
        let list = crate::malloc::realloc(a.list.cast(), room as usize * size_of::<Action>())
            .cast::<Action>();
        if list.is_null() {
            return ENOMEM;
        }
        (a.room, a.list) = (room, list);
    }
    a.list.add(a.used as usize).write(action);
    a.used += 1;
    0
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_init(
    a: *mut posix_spawn_file_actions_t,
) -> c_int {
    *a.cast::<Actions>() = Actions {
        room: 0,
        used: 0,
        list: null_mut(),
    };
    0
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_destroy(
    a: *mut posix_spawn_file_actions_t,
) -> c_int {
    let a = &mut *a.cast::<Actions>();
    for i in 0..a.used as usize {
        if let Action::Chdir(p) | Action::Open(_, p, _, _) = &*a.list.add(i) {
            crate::malloc::free(p.cast());
        }
    }
    crate::malloc::free(a.list.cast());
    a.list = null_mut();
    0
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_addclose(
    a: *mut posix_spawn_file_actions_t,
    fd: c_int,
) -> c_int {
    add(a, Action::Close(fd))
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_adddup2(
    a: *mut posix_spawn_file_actions_t,
    fd: c_int,
    new: c_int,
) -> c_int {
    add(a, Action::Dup(fd, new))
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_addopen(
    a: *mut posix_spawn_file_actions_t,
    fd: c_int,
    path: *const c_char,
    flags: c_int,
    mode: libc::mode_t,
) -> c_int {
    let path = crate::mem::strdup(path);
    if path.is_null() {
        return ENOMEM;
    }
    add(a, Action::Open(fd, path, flags, mode))
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_addchdir_np(
    a: *mut posix_spawn_file_actions_t,
    path: *const c_char,
) -> c_int {
    let path = crate::mem::strdup(path);
    if path.is_null() {
        return ENOMEM;
    }
    add(a, Action::Chdir(path))
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_addfchdir_np(
    a: *mut posix_spawn_file_actions_t,
    fd: c_int,
) -> c_int {
    add(a, Action::Fchdir(fd))
}

/// What the child finds in our memory, where it also leaves its error.
struct Order {
    path: *const c_char,
    search: bool,
    actions: *const Actions,
    attr: *const Attr,
    argv: *const *const c_char,
    envp: *const *const c_char,
    /// The signals that the caller had blocked.
    mask: u64,
    error: c_int,
}

unsafe fn act(action: &Action) -> isize {
    match *action {
        Action::Close(fd) => {
            // It may be closed already.
            sys!(libc::SYS_close, fd);
            0
        }
        // dup2() would leave the flag alone that closes it.
        Action::Dup(fd, new) if fd == new => match sys!(libc::SYS_fcntl, fd, libc::F_GETFD, 0) {
            flags if flags < 0 => flags,
            flags => sys!(
                libc::SYS_fcntl,
                fd,
                libc::F_SETFD,
                flags as c_int & !libc::FD_CLOEXEC
            ),
        },
        Action::Dup(fd, new) => sys!(libc::SYS_dup2, fd, new),
        Action::Chdir(path) => sys!(libc::SYS_chdir, path),
        Action::Fchdir(fd) => sys!(libc::SYS_fchdir, fd),
        Action::Open(fd, path, flags, mode) => {
            let new = sys!(libc::SYS_openat, libc::AT_FDCWD, path, flags, mode);
            if new < 0 || new == fd as isize {
                return new;
            }
            let r = sys!(libc::SYS_dup2, new, fd);
            sys!(libc::SYS_close, new);
            r
        }
    }
}

unsafe fn prepare(o: &Order) -> isize {
    let none = Attr {
        flags: 0,
        group: 0,
        default: core::mem::zeroed(),
        mask: core::mem::zeroed(),
        priority: 0,
        policy: 0,
        cgroup: -1,
    };
    let a = if o.attr.is_null() { &none } else { &*o.attr };
    let has = |flag: c_int| c_int::from(a.flags) & flag != 0;
    let default = if has(libc::POSIX_SPAWN_SETSIGDEF) {
        *(&raw const a.default).cast::<u64>()
    } else {
        0
    };
    let mut reset: libc::sigaction = core::mem::zeroed();
    reset.sa_sigaction = libc::SIG_DFL;
    for sig in 1..=64 {
        // A handler of ours must not run in a process that shares our memory.
        let mut now: libc::sigaction = core::mem::zeroed();
        let wanted = default & (1 << (sig - 1)) != 0;
        if !wanted {
            crate::signal::set_action(sig, null(), &raw mut now);
        }
        if wanted || (now.sa_sigaction != libc::SIG_DFL && now.sa_sigaction != libc::SIG_IGN) {
            crate::signal::set_action(sig, &raw const reset, null_mut());
        }
    }
    let mut r = 0;
    if has(libc::POSIX_SPAWN_SETSCHEDULER) {
        r = sys!(
            libc::SYS_sched_setscheduler,
            0,
            a.policy,
            &raw const a.priority
        );
    }
    if r >= 0 && has(0x80) {
        r = sys!(libc::SYS_setsid);
    }
    if r >= 0 && has(libc::POSIX_SPAWN_SETPGROUP) {
        r = sys!(libc::SYS_setpgid, 0, a.group);
    }
    if r >= 0 && has(libc::POSIX_SPAWN_RESETIDS) {
        r = sys!(libc::SYS_setresuid, -1_i32, sys!(libc::SYS_getuid), -1_i32);
        if r >= 0 {
            r = sys!(libc::SYS_setresgid, -1_i32, sys!(libc::SYS_getgid), -1_i32);
        }
    }
    if !o.actions.is_null() {
        for i in 0..(*o.actions).used as usize {
            if r < 0 {
                break;
            }
            r = act(&*(*o.actions).list.add(i));
        }
    }
    let mask = if has(libc::POSIX_SPAWN_SETSIGMASK) {
        *(&raw const a.mask).cast::<u64>()
    } else {
        o.mask
    };
    sys!(
        libc::SYS_rt_sigprocmask,
        libc::SIG_SETMASK,
        &raw const mask,
        0,
        8
    );
    r
}

unsafe extern "C" fn child(o: *mut c_void) -> c_int {
    let o = &mut *o.cast::<Order>();
    let r = prepare(o);
    if r < 0 {
        o.error = -r as c_int;
    } else {
        if o.search {
            crate::process::execvpe(o.path, o.argv, o.envp);
        } else {
            crate::calls::execve(o.path, o.argv, o.envp);
        }
        o.error = get();
    }
    127
}

unsafe fn spawn(mut o: Order, pid: *mut pid_t, pidfd: *mut c_int) -> c_int {
    let map = sys!(
        libc::SYS_mmap,
        0,
        STACK + 4096,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK,
        -1_i32,
        0
    );
    if map < 0 && map > -4096 {
        return -map as c_int;
    }
    sys!(libc::SYS_mprotect, map, 4096, libc::PROT_NONE);
    let before = get();
    let all = !0_u64;
    sys!(
        libc::SYS_rt_sigprocmask,
        libc::SIG_SETMASK,
        &raw const all,
        &raw mut o.mask,
        8
    );
    let cgroup = if o.attr.is_null() || c_int::from((*o.attr).flags) & SET_CGROUP == 0 {
        None
    } else {
        Some((*o.attr).cgroup)
    };
    let flags = (libc::CLONE_VM | libc::CLONE_VFORK) as usize
        | if pidfd.is_null() { 0 } else { CLONE_PIDFD };
    let mut fd: c_int = -1;
    let order = (&raw mut o).cast::<c_void>();
    let r = if let Some(cgroup) = cgroup {
        let mut args: libc::clone_args = core::mem::zeroed();
        args.flags = flags as u64 | CLONE_INTO_CGROUP;
        args.pidfd = &raw mut fd as u64;
        args.exit_signal = libc::SIGCHLD as u64;
        args.stack = map as u64 + 4096;
        args.stack_size = STACK as u64;
        args.cgroup = cgroup as u64;
        crate::arch::clone3(&raw const args, size_of::<libc::clone_args>(), child, order)
    } else {
        let top = (map as usize + 4096 + STACK) as *mut c_void;
        crate::arch::clone(
            child,
            top,
            flags | libc::SIGCHLD as usize,
            order,
            &raw mut fd,
            null_mut(),
            null_mut(),
        )
    };
    let mut error = 0;
    if r < 0 {
        error = -r as c_int;
    } else if o.error != 0 {
        error = o.error;
        while sys!(libc::SYS_wait4, r, 0, 0, 0) == -(libc::EINTR as isize) {}
        if fd >= 0 {
            sys!(libc::SYS_close, fd);
        }
    } else {
        if !pid.is_null() {
            *pid = r as pid_t;
        }
        if !pidfd.is_null() {
            *pidfd = fd;
        }
    }
    sys!(
        libc::SYS_rt_sigprocmask,
        libc::SIG_SETMASK,
        &raw const o.mask,
        0,
        8
    );
    sys!(libc::SYS_munmap, map, STACK + 4096);
    // The child has used our `errno`.
    crate::errno::set(before);
    error
}

macro_rules! spawns {
    ($($name:ident $kind:ident $search:literal;)*) => {$(
        #[no_mangle]
        pub unsafe extern "C" fn $name(
            out: *mut c_int,
            path: *const c_char,
            actions: *const posix_spawn_file_actions_t,
            attr: *const posix_spawnattr_t,
            argv: *const *const c_char,
            envp: *const *const c_char,
        ) -> c_int {
            if path.is_null() {
                return EINVAL;
            }
            let o = Order { path, search: $search, actions: actions.cast(), attr: attr.cast(), argv, envp, mask: 0, error: 0 };
            spawns!($kind o out)
        }
    )*};
    (pid $o:ident $out:ident) => { spawn($o, $out, null_mut()) };
    (pidfd $o:ident $out:ident) => { spawn($o, null_mut(), $out) };
}

spawns! {
    posix_spawn pid false;
    posix_spawnp pid true;
    pidfd_spawn pidfd false;
    pidfd_spawnp pidfd true;
}
