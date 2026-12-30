//! Functions that are system calls and nothing else: arguments go in as they are, and an error comes out as `errno`.
use crate::errno::{check, fail};
use crate::util::sys;
use core::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void};
use core::ptr::null;
use libc::*;

type Path = *const c_char;
/// What the kernel takes as the size of a set of signals. The C library's is larger.
const SET: usize = 8;

macro_rules! calls {
    ($($name:ident($($a:ident: $t:ty),*) -> $r:ty = $n:ident($($v:expr),*);)*) => {$(
        #[no_mangle]
        pub unsafe extern "C" fn $name($($a: $t),*) -> $r {
            check(sys!($n $(, $v)*)) as $r
        }
    )*};
}

calls! {
    // Descriptors.
    close(fd: c_int) -> c_int = SYS_close(fd);
    close_range(first: c_uint, last: c_uint, flags: c_int) -> c_int = SYS_close_range(first, last, flags);
    dup(fd: c_int) -> c_int = SYS_dup(fd);
    dup2(old: c_int, new: c_int) -> c_int = SYS_dup2(old, new);
    dup3(old: c_int, new: c_int, flags: c_int) -> c_int = SYS_dup3(old, new, flags);
    flock(fd: c_int, op: c_int) -> c_int = SYS_flock(fd, op);
    pipe(fds: *mut c_int) -> c_int = SYS_pipe(fds);
    pipe2(fds: *mut c_int, flags: c_int) -> c_int = SYS_pipe2(fds, flags);
    read(fd: c_int, buf: *mut c_void, n: size_t) -> ssize_t = SYS_read(fd, buf, n);
    write(fd: c_int, buf: *const c_void, n: size_t) -> ssize_t = SYS_write(fd, buf, n);
    readv(fd: c_int, v: *const iovec, n: c_int) -> ssize_t = SYS_readv(fd, v, n);
    writev(fd: c_int, v: *const iovec, n: c_int) -> ssize_t = SYS_writev(fd, v, n);
    pread(fd: c_int, buf: *mut c_void, n: size_t, at: off_t) -> ssize_t = SYS_pread64(fd, buf, n, at);
    pread64(fd: c_int, buf: *mut c_void, n: size_t, at: off_t) -> ssize_t = SYS_pread64(fd, buf, n, at);
    pwrite(fd: c_int, buf: *const c_void, n: size_t, at: off_t) -> ssize_t = SYS_pwrite64(fd, buf, n, at);
    pwrite64(fd: c_int, buf: *const c_void, n: size_t, at: off_t) -> ssize_t = SYS_pwrite64(fd, buf, n, at);
    preadv(fd: c_int, v: *const iovec, n: c_int, at: off_t) -> ssize_t = SYS_preadv(fd, v, n, at);
    preadv64(fd: c_int, v: *const iovec, n: c_int, at: off_t) -> ssize_t = SYS_preadv(fd, v, n, at);
    pwritev(fd: c_int, v: *const iovec, n: c_int, at: off_t) -> ssize_t = SYS_pwritev(fd, v, n, at);
    pwritev64(fd: c_int, v: *const iovec, n: c_int, at: off_t) -> ssize_t = SYS_pwritev(fd, v, n, at);
    lseek(fd: c_int, at: off_t, whence: c_int) -> off_t = SYS_lseek(fd, at, whence);
    lseek64(fd: c_int, at: off_t, whence: c_int) -> off_t = SYS_lseek(fd, at, whence);
    sendfile(out: c_int, from: c_int, at: *mut off_t, n: size_t) -> ssize_t = SYS_sendfile(out, from, at, n);
    sendfile64(out: c_int, from: c_int, at: *mut off_t, n: size_t) -> ssize_t = SYS_sendfile(out, from, at, n);
    splice(from: c_int, off_in: *mut off_t, to: c_int, off_out: *mut off_t, n: size_t, flags: c_uint) -> ssize_t
        = SYS_splice(from, off_in, to, off_out, n, flags);
    tee(from: c_int, to: c_int, n: size_t, flags: c_uint) -> ssize_t = SYS_tee(from, to, n, flags);
    copy_file_range(from: c_int, off_in: *mut off_t, to: c_int, off_out: *mut off_t, n: size_t, flags: c_uint) -> ssize_t
        = SYS_copy_file_range(from, off_in, to, off_out, n, flags);
    fsync(fd: c_int) -> c_int = SYS_fsync(fd);
    fdatasync(fd: c_int) -> c_int = SYS_fdatasync(fd);
    syncfs(fd: c_int) -> c_int = SYS_syncfs(fd);
    sync_file_range(fd: c_int, at: off_t, n: off_t, flags: c_uint) -> c_int = SYS_sync_file_range(fd, at, n, flags);
    ftruncate(fd: c_int, len: off_t) -> c_int = SYS_ftruncate(fd, len);
    ftruncate64(fd: c_int, len: off_t) -> c_int = SYS_ftruncate(fd, len);
    truncate(p: Path, len: off_t) -> c_int = SYS_truncate(p, len);
    truncate64(p: Path, len: off_t) -> c_int = SYS_truncate(p, len);
    fallocate(fd: c_int, mode: c_int, at: off_t, len: off_t) -> c_int = SYS_fallocate(fd, mode, at, len);
    fallocate64(fd: c_int, mode: c_int, at: off_t, len: off_t) -> c_int = SYS_fallocate(fd, mode, at, len);
    // The variable argument is a number or a pointer, and either is in the third register.
    ioctl(fd: c_int, request: c_ulong, arg: usize) -> c_int = SYS_ioctl(fd, request, arg);
    fcntl(fd: c_int, cmd: c_int, arg: usize) -> c_int = SYS_fcntl(fd, cmd, arg);
    fcntl64(fd: c_int, cmd: c_int, arg: usize) -> c_int = SYS_fcntl(fd, cmd, arg);

    // Waiting for descriptors.
    poll(fds: *mut pollfd, n: nfds_t, ms: c_int) -> c_int = SYS_poll(fds, n, ms);
    epoll_create(n: c_int) -> c_int = SYS_epoll_create(n);
    epoll_create1(flags: c_int) -> c_int = SYS_epoll_create1(flags);
    epoll_ctl(ep: c_int, op: c_int, fd: c_int, event: *mut epoll_event) -> c_int = SYS_epoll_ctl(ep, op, fd, event);
    epoll_wait(ep: c_int, events: *mut epoll_event, n: c_int, ms: c_int) -> c_int = SYS_epoll_wait(ep, events, n, ms);
    epoll_pwait(ep: c_int, events: *mut epoll_event, n: c_int, ms: c_int, mask: *const sigset_t) -> c_int
        = SYS_epoll_pwait(ep, events, n, ms, mask, SET);
    epoll_pwait2(ep: c_int, events: *mut epoll_event, n: c_int, t: *const timespec, mask: *const sigset_t) -> c_int
        = SYS_epoll_pwait2(ep, events, n, t, mask, SET);
    eventfd(n: c_uint, flags: c_int) -> c_int = SYS_eventfd2(n, flags);
    signalfd(fd: c_int, mask: *const sigset_t, flags: c_int) -> c_int = SYS_signalfd4(fd, mask, SET, flags);
    timerfd_create(clock: clockid_t, flags: c_int) -> c_int = SYS_timerfd_create(clock, flags);
    timerfd_settime(fd: c_int, flags: c_int, new: *const itimerspec, old: *mut itimerspec) -> c_int = SYS_timerfd_settime(fd, flags, new, old);
    timerfd_gettime(fd: c_int, t: *mut itimerspec) -> c_int = SYS_timerfd_gettime(fd, t);
    inotify_init() -> c_int = SYS_inotify_init();
    inotify_init1(flags: c_int) -> c_int = SYS_inotify_init1(flags);
    inotify_add_watch(fd: c_int, p: Path, mask: u32) -> c_int = SYS_inotify_add_watch(fd, p, mask);
    inotify_rm_watch(fd: c_int, wd: c_int) -> c_int = SYS_inotify_rm_watch(fd, wd);
    fanotify_init(flags: c_uint, event_flags: c_uint) -> c_int = SYS_fanotify_init(flags, event_flags);
    fanotify_mark(fd: c_int, flags: c_uint, mask: u64, dir: c_int, p: Path) -> c_int = SYS_fanotify_mark(fd, flags, mask, dir, p);

    // Files and directories.
    open(p: Path, flags: c_int, mode: mode_t) -> c_int = SYS_openat(AT_FDCWD, p, flags, mode);
    open64(p: Path, flags: c_int, mode: mode_t) -> c_int = SYS_openat(AT_FDCWD, p, flags, mode);
    openat(dir: c_int, p: Path, flags: c_int, mode: mode_t) -> c_int = SYS_openat(dir, p, flags, mode);
    openat64(dir: c_int, p: Path, flags: c_int, mode: mode_t) -> c_int = SYS_openat(dir, p, flags, mode);
    creat(p: Path, mode: mode_t) -> c_int = SYS_creat(p, mode);
    stat(p: Path, st: *mut stat) -> c_int = SYS_newfstatat(AT_FDCWD, p, st, 0);
    stat64(p: Path, st: *mut stat64) -> c_int = SYS_newfstatat(AT_FDCWD, p, st, 0);
    lstat(p: Path, st: *mut stat) -> c_int = SYS_newfstatat(AT_FDCWD, p, st, AT_SYMLINK_NOFOLLOW);
    lstat64(p: Path, st: *mut stat64) -> c_int = SYS_newfstatat(AT_FDCWD, p, st, AT_SYMLINK_NOFOLLOW);
    fstat(fd: c_int, st: *mut stat) -> c_int = SYS_fstat(fd, st);
    fstat64(fd: c_int, st: *mut stat64) -> c_int = SYS_fstat(fd, st);
    fstatat(dir: c_int, p: Path, st: *mut stat, flags: c_int) -> c_int = SYS_newfstatat(dir, p, st, flags);
    fstatat64(dir: c_int, p: Path, st: *mut stat64, flags: c_int) -> c_int = SYS_newfstatat(dir, p, st, flags);
    statx(dir: c_int, p: Path, flags: c_int, mask: c_uint, st: *mut statx) -> c_int = SYS_statx(dir, p, flags, mask, st);
    statfs(p: Path, st: *mut statfs) -> c_int = SYS_statfs(p, st);
    statfs64(p: Path, st: *mut statfs64) -> c_int = SYS_statfs(p, st);
    fstatfs(fd: c_int, st: *mut statfs) -> c_int = SYS_fstatfs(fd, st);
    fstatfs64(fd: c_int, st: *mut statfs64) -> c_int = SYS_fstatfs(fd, st);
    access(p: Path, mode: c_int) -> c_int = SYS_access(p, mode);
    chdir(p: Path) -> c_int = SYS_chdir(p);
    fchdir(fd: c_int) -> c_int = SYS_fchdir(fd);
    chroot(p: Path) -> c_int = SYS_chroot(p);
    pivot_root(new: Path, old: Path) -> c_int = SYS_pivot_root(new, old);
    chmod(p: Path, mode: mode_t) -> c_int = SYS_chmod(p, mode);
    fchmod(fd: c_int, mode: mode_t) -> c_int = SYS_fchmod(fd, mode);
    chown(p: Path, uid: uid_t, gid: gid_t) -> c_int = SYS_chown(p, uid, gid);
    lchown(p: Path, uid: uid_t, gid: gid_t) -> c_int = SYS_lchown(p, uid, gid);
    fchown(fd: c_int, uid: uid_t, gid: gid_t) -> c_int = SYS_fchown(fd, uid, gid);
    fchownat(dir: c_int, p: Path, uid: uid_t, gid: gid_t, flags: c_int) -> c_int = SYS_fchownat(dir, p, uid, gid, flags);
    link(old: Path, new: Path) -> c_int = SYS_link(old, new);
    linkat(old_dir: c_int, old: Path, new_dir: c_int, new: Path, flags: c_int) -> c_int = SYS_linkat(old_dir, old, new_dir, new, flags);
    symlink(target: Path, p: Path) -> c_int = SYS_symlink(target, p);
    symlinkat(target: Path, dir: c_int, p: Path) -> c_int = SYS_symlinkat(target, dir, p);
    readlink(p: Path, buf: *mut c_char, n: size_t) -> ssize_t = SYS_readlink(p, buf, n);
    readlinkat(dir: c_int, p: Path, buf: *mut c_char, n: size_t) -> ssize_t = SYS_readlinkat(dir, p, buf, n);
    unlink(p: Path) -> c_int = SYS_unlink(p);
    unlinkat(dir: c_int, p: Path, flags: c_int) -> c_int = SYS_unlinkat(dir, p, flags);
    rmdir(p: Path) -> c_int = SYS_rmdir(p);
    mkdir(p: Path, mode: mode_t) -> c_int = SYS_mkdir(p, mode);
    mkdirat(dir: c_int, p: Path, mode: mode_t) -> c_int = SYS_mkdirat(dir, p, mode);
    mknod(p: Path, mode: mode_t, dev: dev_t) -> c_int = SYS_mknod(p, mode, dev);
    mknodat(dir: c_int, p: Path, mode: mode_t, dev: dev_t) -> c_int = SYS_mknodat(dir, p, mode, dev);
    mkfifo(p: Path, mode: mode_t) -> c_int = SYS_mknod(p, mode | S_IFIFO, 0);
    mkfifoat(dir: c_int, p: Path, mode: mode_t) -> c_int = SYS_mknodat(dir, p, mode | S_IFIFO, 0);
    rename(old: Path, new: Path) -> c_int = SYS_rename(old, new);
    renameat(old_dir: c_int, old: Path, new_dir: c_int, new: Path) -> c_int = SYS_renameat(old_dir, old, new_dir, new);
    renameat2(old_dir: c_int, old: Path, new_dir: c_int, new: Path, flags: c_uint) -> c_int = SYS_renameat2(old_dir, old, new_dir, new, flags);
    umask(mode: mode_t) -> mode_t = SYS_umask(mode);
    utimensat(dir: c_int, p: Path, t: *const timespec, flags: c_int) -> c_int = SYS_utimensat(dir, p, t, flags);
    futimens(fd: c_int, t: *const timespec) -> c_int = SYS_utimensat(fd, 0, t, 0);
    utimes(p: Path, t: *const timeval) -> c_int = SYS_utimes(p, t);
    name_to_handle_at(dir: c_int, p: Path, handle: *mut c_void, id: *mut c_int, flags: c_int) -> c_int
        = SYS_name_to_handle_at(dir, p, handle, id, flags);
    open_by_handle_at(mount: c_int, handle: *mut c_void, flags: c_int) -> c_int = SYS_open_by_handle_at(mount, handle, flags);
    memfd_create(name: Path, flags: c_uint) -> c_int = SYS_memfd_create(name, flags);
    getxattr(p: Path, name: Path, v: *mut c_void, n: size_t) -> ssize_t = SYS_getxattr(p, name, v, n);
    lgetxattr(p: Path, name: Path, v: *mut c_void, n: size_t) -> ssize_t = SYS_lgetxattr(p, name, v, n);
    fgetxattr(fd: c_int, name: Path, v: *mut c_void, n: size_t) -> ssize_t = SYS_fgetxattr(fd, name, v, n);
    setxattr(p: Path, name: Path, v: *const c_void, n: size_t, flags: c_int) -> c_int = SYS_setxattr(p, name, v, n, flags);
    lsetxattr(p: Path, name: Path, v: *const c_void, n: size_t, flags: c_int) -> c_int = SYS_lsetxattr(p, name, v, n, flags);
    fsetxattr(fd: c_int, name: Path, v: *const c_void, n: size_t, flags: c_int) -> c_int = SYS_fsetxattr(fd, name, v, n, flags);
    listxattr(p: Path, list: *mut c_char, n: size_t) -> ssize_t = SYS_listxattr(p, list, n);
    llistxattr(p: Path, list: *mut c_char, n: size_t) -> ssize_t = SYS_llistxattr(p, list, n);
    flistxattr(fd: c_int, list: *mut c_char, n: size_t) -> ssize_t = SYS_flistxattr(fd, list, n);
    removexattr(p: Path, name: Path) -> c_int = SYS_removexattr(p, name);
    lremovexattr(p: Path, name: Path) -> c_int = SYS_lremovexattr(p, name);
    fremovexattr(fd: c_int, name: Path) -> c_int = SYS_fremovexattr(fd, name);

    // Mounts, modules, the whole system.
    mount(source: Path, p: Path, kind: Path, flags: c_ulong, data: *const c_void) -> c_int = SYS_mount(source, p, kind, flags, data);
    umount2(p: Path, flags: c_int) -> c_int = SYS_umount2(p, flags);
    umount(p: Path) -> c_int = SYS_umount2(p, 0);
    swapon(p: Path, flags: c_int) -> c_int = SYS_swapon(p, flags);
    swapoff(p: Path) -> c_int = SYS_swapoff(p);
    sethostname(name: Path, n: size_t) -> c_int = SYS_sethostname(name, n);
    setdomainname(name: Path, n: size_t) -> c_int = SYS_setdomainname(name, n);
    uname(u: *mut utsname) -> c_int = SYS_uname(u);
    sysinfo(i: *mut sysinfo) -> c_int = SYS_sysinfo(i);
    reboot(cmd: c_int) -> c_int = SYS_reboot(0xfee1_dead_u32, 0x2812_1969, cmd, 0);
    settimeofday(t: *const timeval, z: *const c_void) -> c_int = SYS_settimeofday(t, z);
    clock_settime(clock: clockid_t, t: *const timespec) -> c_int = SYS_clock_settime(clock, t);
    clock_getres(clock: clockid_t, t: *mut timespec) -> c_int = SYS_clock_getres(clock, t);
    clock_adjtime(clock: clockid_t, t: *mut timex) -> c_int = SYS_clock_adjtime(clock, t);
    adjtimex(t: *mut timex) -> c_int = SYS_adjtimex(t);
    getrandom(buf: *mut c_void, n: size_t, flags: c_uint) -> ssize_t = SYS_getrandom(buf, n, flags);
    klogctl(kind: c_int, buf: *mut c_char, n: c_int) -> c_int = SYS_syslog(kind, buf, n);
    quotactl(cmd: c_int, special: Path, id: c_int, addr: *mut c_char) -> c_int = SYS_quotactl(cmd, special, id, addr);

    // Memory.
    mmap(at: *mut c_void, n: size_t, prot: c_int, flags: c_int, fd: c_int, off: off_t) -> *mut c_void = SYS_mmap(at, n, prot, flags, fd, off);
    mmap64(at: *mut c_void, n: size_t, prot: c_int, flags: c_int, fd: c_int, off: off_t) -> *mut c_void = SYS_mmap(at, n, prot, flags, fd, off);
    munmap(at: *mut c_void, n: size_t) -> c_int = SYS_munmap(at, n);
    mremap(at: *mut c_void, old: size_t, new: size_t, flags: c_int, to: *mut c_void) -> *mut c_void = SYS_mremap(at, old, new, flags, to);
    mprotect(at: *mut c_void, n: size_t, prot: c_int) -> c_int = SYS_mprotect(at, n, prot);
    madvise(at: *mut c_void, n: size_t, advice: c_int) -> c_int = SYS_madvise(at, n, advice);
    msync(at: *mut c_void, n: size_t, flags: c_int) -> c_int = SYS_msync(at, n, flags);
    mlock(at: *const c_void, n: size_t) -> c_int = SYS_mlock(at, n);
    mlock2(at: *const c_void, n: size_t, flags: c_uint) -> c_int = SYS_mlock2(at, n, flags);
    munlock(at: *const c_void, n: size_t) -> c_int = SYS_munlock(at, n);
    mlockall(flags: c_int) -> c_int = SYS_mlockall(flags);
    munlockall() -> c_int = SYS_munlockall();
    mincore(at: *mut c_void, n: size_t, v: *mut u8) -> c_int = SYS_mincore(at, n, v);
    process_vm_readv(pid: pid_t, l: *const iovec, ln: c_ulong, r: *const iovec, rn: c_ulong, flags: c_ulong) -> ssize_t
        = SYS_process_vm_readv(pid, l, ln, r, rn, flags);
    process_vm_writev(pid: pid_t, l: *const iovec, ln: c_ulong, r: *const iovec, rn: c_ulong, flags: c_ulong) -> ssize_t
        = SYS_process_vm_writev(pid, l, ln, r, rn, flags);

    // Processes.
    getpid() -> pid_t = SYS_getpid();
    getppid() -> pid_t = SYS_getppid();
    gettid() -> pid_t = SYS_gettid();
    getpgrp() -> pid_t = SYS_getpgrp();
    getpgid(pid: pid_t) -> pid_t = SYS_getpgid(pid);
    setpgid(pid: pid_t, group: pid_t) -> c_int = SYS_setpgid(pid, group);
    getsid(pid: pid_t) -> pid_t = SYS_getsid(pid);
    setsid() -> pid_t = SYS_setsid();
    getuid() -> uid_t = SYS_getuid();
    geteuid() -> uid_t = SYS_geteuid();
    getgid() -> gid_t = SYS_getgid();
    getegid() -> gid_t = SYS_getegid();
    getresuid(r: *mut uid_t, e: *mut uid_t, s: *mut uid_t) -> c_int = SYS_getresuid(r, e, s);
    getresgid(r: *mut gid_t, e: *mut gid_t, s: *mut gid_t) -> c_int = SYS_getresgid(r, e, s);
    getgroups(n: c_int, list: *mut gid_t) -> c_int = SYS_getgroups(n, list);
    setfsuid(uid: uid_t) -> c_int = SYS_setfsuid(uid);
    setfsgid(gid: gid_t) -> c_int = SYS_setfsgid(gid);
    kill(pid: pid_t, sig: c_int) -> c_int = SYS_kill(pid, sig);
    tgkill(pid: pid_t, tid: pid_t, sig: c_int) -> c_int = SYS_tgkill(pid, tid, sig);
    wait4(pid: pid_t, status: *mut c_int, options: c_int, usage: *mut rusage) -> pid_t = SYS_wait4(pid, status, options, usage);
    waitpid(pid: pid_t, status: *mut c_int, options: c_int) -> pid_t = SYS_wait4(pid, status, options, 0);
    wait(status: *mut c_int) -> pid_t = SYS_wait4(-1_i32, status, 0, 0);
    waitid(kind: idtype_t, id: id_t, info: *mut siginfo_t, options: c_int) -> c_int = SYS_waitid(kind, id, info, options, 0);
    execve(p: Path, argv: *const *const c_char, envp: *const *const c_char) -> c_int = SYS_execve(p, argv, envp);
    execveat(dir: c_int, p: Path, argv: *const *const c_char, envp: *const *const c_char, flags: c_int) -> c_int
        = SYS_execveat(dir, p, argv, envp, flags);
    unshare(flags: c_int) -> c_int = SYS_unshare(flags);
    setns(fd: c_int, kind: c_int) -> c_int = SYS_setns(fd, kind);
    personality(p: c_ulong) -> c_int = SYS_personality(p);
    prctl(op: c_int, a: c_ulong, b: c_ulong, c: c_ulong, d: c_ulong) -> c_int = SYS_prctl(op, a, b, c, d);
    capget(header: *mut c_void, data: *mut c_void) -> c_int = SYS_capget(header, data);
    capset(header: *mut c_void, data: *const c_void) -> c_int = SYS_capset(header, data);
    getrlimit(what: c_uint, l: *mut rlimit) -> c_int = SYS_prlimit64(0, what, 0, l);
    getrlimit64(what: c_uint, l: *mut rlimit) -> c_int = SYS_prlimit64(0, what, 0, l);
    setrlimit(what: c_uint, l: *const rlimit) -> c_int = SYS_prlimit64(0, what, l, 0);
    setrlimit64(what: c_uint, l: *const rlimit) -> c_int = SYS_prlimit64(0, what, l, 0);
    prlimit(pid: pid_t, what: c_uint, new: *const rlimit, old: *mut rlimit) -> c_int = SYS_prlimit64(pid, what, new, old);
    prlimit64(pid: pid_t, what: c_uint, new: *const rlimit, old: *mut rlimit) -> c_int = SYS_prlimit64(pid, what, new, old);
    getrusage(who: c_int, u: *mut rusage) -> c_int = SYS_getrusage(who, u);
    setpriority(which: c_uint, who: id_t, prio: c_int) -> c_int = SYS_setpriority(which, who, prio);
    sched_yield() -> c_int = SYS_sched_yield();
    sched_setaffinity(pid: pid_t, n: size_t, set: *const cpu_set_t) -> c_int = SYS_sched_setaffinity(pid, n, set);
    sched_getparam(pid: pid_t, p: *mut sched_param) -> c_int = SYS_sched_getparam(pid, p);
    sched_setparam(pid: pid_t, p: *const sched_param) -> c_int = SYS_sched_setparam(pid, p);
    sched_getscheduler(pid: pid_t) -> c_int = SYS_sched_getscheduler(pid);
    sched_setscheduler(pid: pid_t, policy: c_int, p: *const sched_param) -> c_int = SYS_sched_setscheduler(pid, policy, p);
    sched_get_priority_max(policy: c_int) -> c_int = SYS_sched_get_priority_max(policy);
    sched_get_priority_min(policy: c_int) -> c_int = SYS_sched_get_priority_min(policy);
    alarm(s: c_uint) -> c_uint = SYS_alarm(s);
    pause() -> c_int = SYS_pause();
    setitimer(which: c_int, new: *const itimerval, old: *mut itimerval) -> c_int = SYS_setitimer(which, new, old);
    getitimer(which: c_int, t: *mut itimerval) -> c_int = SYS_getitimer(which, t);
    nanosleep(t: *const timespec, left: *mut timespec) -> c_int = SYS_nanosleep(t, left);
    pidfd_open(pid: pid_t, flags: c_uint) -> c_int = SYS_pidfd_open(pid, flags);
    pidfd_getfd(fd: c_int, target: c_int, flags: c_uint) -> c_int = SYS_pidfd_getfd(fd, target, flags);
    pidfd_send_signal(fd: c_int, sig: c_int, info: *const siginfo_t, flags: c_uint) -> c_int = SYS_pidfd_send_signal(fd, sig, info, flags);

    // Signals.
    sigaltstack(new: *const stack_t, old: *mut stack_t) -> c_int = SYS_sigaltstack(new, old);
    sigpending(set: *mut sigset_t) -> c_int = SYS_rt_sigpending(set, SET);
    sigsuspend(mask: *const sigset_t) -> c_int = SYS_rt_sigsuspend(mask, SET);

    // Sockets.
    socket(family: c_int, kind: c_int, protocol: c_int) -> c_int = SYS_socket(family, kind, protocol);
    socketpair(family: c_int, kind: c_int, protocol: c_int, fds: *mut c_int) -> c_int = SYS_socketpair(family, kind, protocol, fds);
    bind(fd: c_int, a: *const sockaddr, n: socklen_t) -> c_int = SYS_bind(fd, a, n);
    connect(fd: c_int, a: *const sockaddr, n: socklen_t) -> c_int = SYS_connect(fd, a, n);
    listen(fd: c_int, n: c_int) -> c_int = SYS_listen(fd, n);
    accept(fd: c_int, a: *mut sockaddr, n: *mut socklen_t) -> c_int = SYS_accept(fd, a, n);
    accept4(fd: c_int, a: *mut sockaddr, n: *mut socklen_t, flags: c_int) -> c_int = SYS_accept4(fd, a, n, flags);
    shutdown(fd: c_int, how: c_int) -> c_int = SYS_shutdown(fd, how);
    getsockname(fd: c_int, a: *mut sockaddr, n: *mut socklen_t) -> c_int = SYS_getsockname(fd, a, n);
    getpeername(fd: c_int, a: *mut sockaddr, n: *mut socklen_t) -> c_int = SYS_getpeername(fd, a, n);
    getsockopt(fd: c_int, level: c_int, name: c_int, v: *mut c_void, n: *mut socklen_t) -> c_int = SYS_getsockopt(fd, level, name, v, n);
    setsockopt(fd: c_int, level: c_int, name: c_int, v: *const c_void, n: socklen_t) -> c_int = SYS_setsockopt(fd, level, name, v, n);
    send(fd: c_int, buf: *const c_void, n: size_t, flags: c_int) -> ssize_t = SYS_sendto(fd, buf, n, flags, 0, 0);
    sendto(fd: c_int, buf: *const c_void, n: size_t, flags: c_int, a: *const sockaddr, an: socklen_t) -> ssize_t
        = SYS_sendto(fd, buf, n, flags, a, an);
    recv(fd: c_int, buf: *mut c_void, n: size_t, flags: c_int) -> ssize_t = SYS_recvfrom(fd, buf, n, flags, 0, 0);
    recvfrom(fd: c_int, buf: *mut c_void, n: size_t, flags: c_int, a: *mut sockaddr, an: *mut socklen_t) -> ssize_t
        = SYS_recvfrom(fd, buf, n, flags, a, an);
    sendmsg(fd: c_int, m: *const msghdr, flags: c_int) -> ssize_t = SYS_sendmsg(fd, m, flags);
    recvmsg(fd: c_int, m: *mut msghdr, flags: c_int) -> ssize_t = SYS_recvmsg(fd, m, flags);
    sendmmsg(fd: c_int, m: *mut mmsghdr, n: c_uint, flags: c_int) -> c_int = SYS_sendmmsg(fd, m, n, flags);
}

/// All seven are read, also if the caller has given fewer: the last one from the stack, where something is in any case.
#[no_mangle]
pub unsafe extern "C" fn syscall(
    n: c_long,
    a: usize,
    b: usize,
    c: usize,
    d: usize,
    e: usize,
    f: usize,
) -> c_long {
    check(crate::arch::syscall6(n, [a, b, c, d, e, f])) as c_long
}

#[no_mangle]
pub unsafe extern "C" fn sync() {
    sys!(SYS_sync);
}

#[no_mangle]
pub unsafe extern "C" fn _exit(status: c_int) -> ! {
    sys!(SYS_exit_group, status);
    crate::arch::trap()
}

#[no_mangle]
pub unsafe extern "C" fn _Exit(status: c_int) -> ! {
    _exit(status)
}

/// The kernel writes the time that is left into its argument, which is const here.
#[no_mangle]
pub unsafe extern "C" fn ppoll(
    fds: *mut pollfd,
    n: nfds_t,
    t: *const timespec,
    mask: *const sigset_t,
) -> c_int {
    let mut left = if t.is_null() {
        timespec {
            tv_sec: 0,
            tv_nsec: 0,
        }
    } else {
        *t
    };
    let p = if t.is_null() { null() } else { &raw mut left };
    check(sys!(SYS_ppoll, fds, n, p, mask, SET)) as c_int
}

/// The kernel returns 20 minus the nice level, so that there is no confusion with an error.
#[no_mangle]
pub unsafe extern "C" fn getpriority(which: c_uint, who: id_t) -> c_int {
    let r = check(sys!(SYS_getpriority, which, who)) as c_int;
    if r < 0 {
        r
    } else {
        20 - r
    }
}

#[no_mangle]
pub unsafe extern "C" fn nice(by: c_int) -> c_int {
    crate::errno::set(0);
    let now = getpriority(PRIO_PROCESS, 0);
    if now == -1 && crate::errno::get() != 0 {
        return -1;
    }
    if setpriority(PRIO_PROCESS, 0, now.saturating_add(by)) < 0 {
        return if crate::errno::get() == EACCES {
            fail(EPERM)
        } else {
            -1
        };
    }
    getpriority(PRIO_PROCESS, 0)
}

#[no_mangle]
pub unsafe extern "C" fn sched_getaffinity(pid: pid_t, n: size_t, set: *mut cpu_set_t) -> c_int {
    let r = check(sys!(
        SYS_sched_getaffinity,
        pid,
        n.min(c_int::MAX as usize),
        set
    ));
    if r < 0 {
        return -1;
    }
    crate::mem::memset(set.cast::<u8>().add(r as usize).cast(), 0, n - r as usize);
    0
}

#[no_mangle]
pub unsafe extern "C" fn sched_getcpu() -> c_int {
    let mut cpu: c_uint = 0;
    if check(sys!(SYS_getcpu, &raw mut cpu, 0, 0)) < 0 {
        -1
    } else {
        cpu as c_int
    }
}

#[no_mangle]
pub unsafe extern "C" fn clock_nanosleep(
    clock: clockid_t,
    flags: c_int,
    t: *const timespec,
    left: *mut timespec,
) -> c_int {
    if clock == CLOCK_THREAD_CPUTIME_ID {
        return EINVAL;
    }
    -sys!(SYS_clock_nanosleep, clock, flags, t, left) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn sleep(s: c_uint) -> c_uint {
    let mut t = timespec {
        tv_sec: time_t::from(s),
        tv_nsec: 0,
    };
    if nanosleep(&raw const t, &raw mut t) == 0 {
        0
    } else {
        t.tv_sec as c_uint
    }
}

#[no_mangle]
pub unsafe extern "C" fn usleep(us: c_uint) -> c_int {
    nanosleep(
        &timespec {
            tv_sec: time_t::from(us / 1_000_000),
            tv_nsec: c_long::from(us % 1_000_000) * 1000,
        },
        null::<timespec>().cast_mut(),
    )
}

#[no_mangle]
pub unsafe extern "C" fn posix_fadvise(fd: c_int, at: off_t, len: off_t, advice: c_int) -> c_int {
    -sys!(SYS_fadvise64, fd, at, len, advice) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn posix_fadvise64(fd: c_int, at: off_t, len: off_t, advice: c_int) -> c_int {
    posix_fadvise(fd, at, len, advice)
}

/// For a file system that cannot do it: writes to each block. Another process must not write there meanwhile, as the manual of glibc says too.
unsafe fn fill(fd: c_int, at: off_t, len: off_t) -> c_int {
    let Some(end) = at.checked_add(len) else {
        return EFBIG;
    };
    let mut st: stat64 = core::mem::zeroed();
    let r = sys!(SYS_fstat, fd, &raw mut st);
    if r < 0 {
        return -r as c_int;
    }
    if st.st_mode & S_IFMT != S_IFREG {
        return if st.st_mode & S_IFMT == S_IFIFO {
            ESPIPE
        } else {
            ENODEV
        };
    }
    // One byte in each block, which gets the value that it has: 0 behind the end of the file.
    let block = st.st_blksize.max(512);
    let mut i = at;
    loop {
        let mut byte = 0_u8;
        if i < st.st_size {
            let r = sys!(SYS_pread64, fd, &raw mut byte, 1, i);
            if r < 0 {
                return -r as c_int;
            }
        }
        let r = sys!(SYS_pwrite64, fd, &raw const byte, 1, i);
        if r < 0 {
            return -r as c_int;
        }
        if i == end - 1 {
            return 0;
        }
        i = (i / block + 1).saturating_mul(block).min(end - 1);
    }
}

#[no_mangle]
pub unsafe extern "C" fn posix_fallocate(fd: c_int, at: off_t, len: off_t) -> c_int {
    match -sys!(SYS_fallocate, fd, 0, at, len) as c_int {
        EOPNOTSUPP if at >= 0 && len > 0 => fill(fd, at, len),
        e => e,
    }
}

#[no_mangle]
pub unsafe extern "C" fn posix_fallocate64(fd: c_int, at: off_t, len: off_t) -> c_int {
    posix_fallocate(fd, at, len)
}

#[no_mangle]
pub unsafe extern "C" fn getentropy(buf: *mut c_void, n: size_t) -> c_int {
    if n > 256 {
        return fail(EIO);
    }
    let mut done = 0;
    while done < n {
        let r = sys!(SYS_getrandom, buf.add(done), n - done, 0);
        if r == -(EINTR as isize) {
            continue;
        }
        if check(r) < 0 {
            return -1;
        }
        done += r as usize;
    }
    0
}

/// `PTRACE_PEEK*` return the word itself.
#[no_mangle]
pub unsafe extern "C" fn ptrace(request: c_uint, pid: pid_t, addr: usize, data: usize) -> c_long {
    let mut word: c_long = 0;
    let peek = matches!(request, PTRACE_PEEKTEXT | PTRACE_PEEKDATA | PTRACE_PEEKUSER);
    let r = check(sys!(
        SYS_ptrace,
        request,
        pid,
        addr,
        if peek { &raw mut word as usize } else { data }
    )) as c_long;
    if peek && r >= 0 {
        crate::errno::set(0);
        return word;
    }
    r
}

/// One thread alone would change its identity. glibc makes the others follow by a signal. Programs here do this before they start threads, and one
/// that does not gets an error and not half a change.
macro_rules! identity {
    ($($name:ident($($a:ident: $t:ty),*) = $n:ident($($v:expr),*);)*) => {$(
        #[no_mangle]
        pub unsafe extern "C" fn $name($($a: $t),*) -> c_int {
            if crate::thread::count() > 1 {
                return fail(EAGAIN);
            }
            check(sys!($n $(, $v)*)) as c_int
        }
    )*};
}

identity! {
    setuid(uid: uid_t) = SYS_setuid(uid);
    setgid(gid: gid_t) = SYS_setgid(gid);
    seteuid(uid: uid_t) = SYS_setresuid(-1_i32, uid, -1_i32);
    setegid(gid: gid_t) = SYS_setresgid(-1_i32, gid, -1_i32);
    setreuid(r: uid_t, e: uid_t) = SYS_setreuid(r, e);
    setregid(r: gid_t, e: gid_t) = SYS_setregid(r, e);
    setresuid(r: uid_t, e: uid_t, s: uid_t) = SYS_setresuid(r, e, s);
    setresgid(r: gid_t, e: gid_t, s: gid_t) = SYS_setresgid(r, e, s);
    setgroups(n: size_t, list: *const gid_t) = SYS_setgroups(n, list);
}
