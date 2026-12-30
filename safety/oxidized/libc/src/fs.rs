use crate::errno::{check, fail, get, set};
use crate::util::{bytes, sys, Line};
use core::ffi::{c_char, c_int, c_long, c_void};
use core::ptr::null_mut;
use libc::{
    dirent, mode_t, size_t, EINVAL, ELOOP, ENAMETOOLONG, ENOENT, ENOSYS, EOPNOTSUPP, ERANGE,
    PATH_MAX,
};

const PATH: usize = PATH_MAX as usize;

/// `DIR`: the kernel's entries have the form of `struct dirent`, so readdir() gives out pointers into the buffer.
pub struct Dir {
    fd: c_int,
    at: usize,
    len: usize,
    position: c_long,
    buffer: Entries,
}

#[repr(align(8))]
struct Entries([u8; 16 << 10]);

#[no_mangle]
pub unsafe extern "C" fn fdopendir(fd: c_int) -> *mut Dir {
    let mut st: libc::stat64 = core::mem::zeroed();
    if crate::calls::fstat64(fd, &raw mut st) < 0 {
        return null_mut();
    }
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        set(libc::ENOTDIR);
        return null_mut();
    }
    let flags = crate::calls::fcntl(fd, libc::F_GETFL, 0);
    if flags < 0 {
        return null_mut();
    }
    if flags & libc::O_ACCMODE == libc::O_WRONLY || flags & libc::O_PATH != 0 {
        set(if flags & libc::O_PATH != 0 {
            libc::EBADF
        } else {
            EINVAL
        });
        return null_mut();
    }
    let d = crate::malloc::malloc(size_of::<Dir>()).cast::<Dir>();
    if !d.is_null() {
        (*d).fd = fd;
        ((*d).at, (*d).len, (*d).position) = (0, 0, 0);
    }
    d
}

#[no_mangle]
pub unsafe extern "C" fn opendir(path: *const c_char) -> *mut Dir {
    let fd = crate::calls::open(
        path,
        libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_DIRECTORY,
        0,
    );
    if fd < 0 {
        return null_mut();
    }
    let d = fdopendir(fd);
    if d.is_null() {
        let e = get();
        crate::calls::close(fd);
        set(e);
    }
    d
}

#[no_mangle]
pub unsafe extern "C" fn readdir64(d: *mut Dir) -> *mut dirent {
    if (*d).at >= (*d).len {
        let r = sys!(
            libc::SYS_getdents64,
            (*d).fd,
            (*d).buffer.0.as_mut_ptr(),
            size_of::<Entries>()
        );
        if r <= 0 {
            // A directory that is gone has no entries.
            if r < 0 && r != -(ENOENT as isize) {
                set(-r as c_int);
            }
            return null_mut();
        }
        ((*d).at, (*d).len) = (0, r as usize);
    }
    let e = (*d).buffer.0.as_mut_ptr().add((*d).at).cast::<dirent>();
    (*d).at += usize::from((*e).d_reclen);
    (*d).position = (*e).d_off;
    e
}

#[no_mangle]
pub unsafe extern "C" fn readdir(d: *mut Dir) -> *mut dirent {
    readdir64(d)
}

#[no_mangle]
pub unsafe extern "C" fn closedir(d: *mut Dir) -> c_int {
    let fd = (*d).fd;
    crate::malloc::free(d.cast());
    crate::calls::close(fd)
}

#[no_mangle]
pub unsafe extern "C" fn dirfd(d: *mut Dir) -> c_int {
    (*d).fd
}

#[no_mangle]
pub unsafe extern "C" fn telldir(d: *mut Dir) -> c_long {
    (*d).position
}

#[no_mangle]
pub unsafe extern "C" fn seekdir(d: *mut Dir, position: c_long) {
    crate::calls::lseek((*d).fd, position, libc::SEEK_SET);
    ((*d).at, (*d).len, (*d).position) = (0, 0, position);
}

#[no_mangle]
pub unsafe extern "C" fn rewinddir(d: *mut Dir) {
    seekdir(d, 0);
}

#[no_mangle]
pub unsafe extern "C" fn getcwd(buffer: *mut c_char, size: size_t) -> *mut c_char {
    if size == 0 && !buffer.is_null() {
        set(EINVAL);
        return null_mut();
    }
    let mut path = [0_u8; PATH];
    let r = check(sys!(libc::SYS_getcwd, path.as_mut_ptr(), path.len()));
    if r < 0 {
        return null_mut();
    }
    // "(unreachable)", which nobody shall take for a relative path.
    if path[0] != b'/' {
        set(ENOENT);
        return null_mut();
    }
    let len = r as usize;
    if size != 0 && size < len {
        set(ERANGE);
        return null_mut();
    }
    let to = if buffer.is_null() {
        crate::malloc::malloc(size.max(len)).cast()
    } else {
        buffer
    };
    if !to.is_null() {
        to.cast::<u8>().copy_from_nonoverlapping(path.as_ptr(), len);
    }
    to
}

/// `$PWD`, if that is where we are: it may lead through symlinks.
#[no_mangle]
pub unsafe extern "C" fn get_current_dir_name() -> *mut c_char {
    let pwd = crate::env::getenv(c"PWD".as_ptr());
    if !pwd.is_null() && *pwd != 0 {
        let (mut a, mut b): (libc::stat64, libc::stat64) =
            (core::mem::zeroed(), core::mem::zeroed());
        if crate::calls::stat64(c".".as_ptr(), &raw mut a) == 0
            && crate::calls::stat64(pwd, &raw mut b) == 0
            && (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino)
        {
            return crate::mem::strdup(pwd);
        }
    }
    getcwd(null_mut(), 0)
}

/// Every symlink replaced by its target, every `.` and `..` gone. All of it has to exist.
#[no_mangle]
pub unsafe extern "C" fn realpath(path: *const c_char, out: *mut c_char) -> *mut c_char {
    let error = |e| {
        set(e);
        null_mut()
    };
    if path.is_null() {
        return error(EINVAL);
    }
    let given = bytes(path);
    if given.is_empty() {
        return error(ENOENT);
    }
    if given.len() >= PATH {
        return error(ENAMETOOLONG);
    }
    // What is still to be looked at, at the end of its buffer, and what is done, without a slash at the end.
    let mut rest = [0_u8; PATH];
    let mut at = PATH - given.len();
    rest[at..].copy_from_slice(given);
    let mut done = [0_u8; PATH + 1];
    let mut len = 0;
    if given[0] != b'/' {
        if getcwd(done.as_mut_ptr().cast(), PATH).is_null() {
            return null_mut();
        }
        len = done.iter().position(|c| *c == 0).unwrap_or(0);
        if len == 1 {
            len = 0;
        }
    }
    let mut links = 0;
    loop {
        while at < PATH && rest[at] == b'/' {
            at += 1;
        }
        if at == PATH {
            break;
        }
        let end = (at..PATH).find(|i| rest[*i] == b'/').unwrap_or(PATH);
        let name = &rest[at..end];
        let must_be_dir = end < PATH;
        if name == b"." {
            at = end;
            continue;
        }
        if name == b".." {
            len = done[..len].iter().rposition(|c| *c == b'/').unwrap_or(0);
            at = end;
            continue;
        }
        if len + 1 + name.len() >= PATH {
            return error(ENAMETOOLONG);
        }
        let before = len;
        done[len] = b'/';
        done[len + 1..len + 1 + name.len()].copy_from_slice(name);
        len += 1 + name.len();
        done[len] = 0;
        at = end;
        let mut target = [0_u8; PATH];
        let n = sys!(libc::SYS_readlink, done.as_ptr(), target.as_mut_ptr(), PATH);
        if n >= 0 {
            let n = n as usize;
            links += 1;
            if links > 40 {
                return error(ELOOP);
            }
            if n == 0 {
                return error(ENOENT);
            }
            if n > at {
                return error(ENAMETOOLONG);
            }
            at -= n;
            rest[at..at + n].copy_from_slice(&target[..n]);
            len = if target[0] == b'/' { 0 } else { before };
        } else if n != -(EINVAL as isize) {
            return error(-n as c_int);
        } else if must_be_dir {
            done[len] = b'/';
            done[len + 1] = 0;
            let mut st: libc::stat64 = core::mem::zeroed();
            let r = sys!(
                libc::SYS_newfstatat,
                libc::AT_FDCWD,
                done.as_ptr(),
                &raw mut st,
                0
            );
            done[len] = 0;
            if r < 0 {
                return error(-r as c_int);
            }
        }
    }
    if len == 0 {
        done[0] = b'/';
        len = 1;
    }
    done[len] = 0;
    if out.is_null() {
        crate::mem::strdup(done.as_ptr().cast())
    } else {
        out.cast::<u8>()
            .copy_from_nonoverlapping(done.as_ptr(), len + 1);
        out
    }
}

/// Puts names into the six X at the end until `make` succeeds.
unsafe fn temporary(
    template: *mut c_char,
    suffix: c_int,
    make: impl Fn(*const c_char) -> c_int,
) -> c_int {
    const LETTERS: &[u8; 62] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let len = crate::mem::strlen(template);
    let Some(x) = usize::try_from(suffix)
        .ok()
        .and_then(|s| len.checked_sub(s + 6))
    else {
        return fail(EINVAL);
    };
    let x = core::slice::from_raw_parts_mut(template.add(x).cast::<u8>(), 6);
    if *x != *b"XXXXXX" {
        return fail(EINVAL);
    }
    for _ in 0..10_000 {
        let mut n = 0_u64;
        if sys!(libc::SYS_getrandom, &raw mut n, 8, libc::GRND_NONBLOCK) != 8 {
            // Early at boot. The names only have to be different, O_EXCL does the rest.
            let mut t: libc::timespec = core::mem::zeroed();
            crate::vdso::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut t);
            n = (t.tv_nsec as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ t.tv_sec as u64
                ^ sys!(libc::SYS_getpid) as u64;
        }
        for c in &mut *x {
            *c = LETTERS[(n % 62) as usize];
            n /= 62;
        }
        let r = make(template);
        if r >= 0 || get() != libc::EEXIST {
            return r;
        }
    }
    x.copy_from_slice(b"XXXXXX");
    fail(libc::EEXIST)
}

#[no_mangle]
pub unsafe extern "C" fn mkostemps(template: *mut c_char, suffix: c_int, flags: c_int) -> c_int {
    let flags = flags & !libc::O_ACCMODE | libc::O_RDWR | libc::O_CREAT | libc::O_EXCL;
    temporary(template, suffix, |p| crate::calls::open(p, flags, 0o600))
}

#[no_mangle]
pub unsafe extern "C" fn mkostemp(template: *mut c_char, flags: c_int) -> c_int {
    mkostemps(template, 0, flags)
}

#[no_mangle]
pub unsafe extern "C" fn mkostemp64(template: *mut c_char, flags: c_int) -> c_int {
    mkostemps(template, 0, flags)
}

#[no_mangle]
pub unsafe extern "C" fn mkstemp(template: *mut c_char) -> c_int {
    mkostemps(template, 0, 0)
}

#[no_mangle]
pub unsafe extern "C" fn mkstemp64(template: *mut c_char) -> c_int {
    mkostemps(template, 0, 0)
}

#[no_mangle]
pub unsafe extern "C" fn mkdtemp(template: *mut c_char) -> *mut c_char {
    if temporary(template, 0, |p| crate::calls::mkdir(p, 0o700)) < 0 {
        null_mut()
    } else {
        template
    }
}

#[no_mangle]
pub unsafe extern "C" fn remove(path: *const c_char) -> c_int {
    let r = crate::calls::unlink(path);
    if r < 0 && get() == libc::EISDIR {
        return crate::calls::rmdir(path);
    }
    r
}

unsafe fn to_statvfs(s: &libc::statfs, v: *mut libc::statvfs) {
    const ST_VALID: u64 = 0x20;
    crate::mem::memset(v.cast(), 0, size_of::<libc::statvfs>());
    (*v).f_bsize = s.f_bsize as u64;
    (*v).f_frsize = if s.f_frsize == 0 {
        s.f_bsize
    } else {
        s.f_frsize
    } as u64;
    (*v).f_blocks = s.f_blocks;
    (*v).f_bfree = s.f_bfree;
    (*v).f_bavail = s.f_bavail;
    (*v).f_files = s.f_files;
    (*v).f_ffree = s.f_ffree;
    (*v).f_favail = s.f_ffree;
    let id: [u32; 2] = core::mem::transmute(s.f_fsid);
    (*v).f_fsid = u64::from(id[1]) << 32 | u64::from(id[0]);
    (*v).f_namemax = s.f_namelen as u64;
    // Behind `f_frsize`, for which the crate has no name.
    (*v).f_flag = *(&raw const s.f_frsize).cast::<u64>().add(1) & !ST_VALID;
}

#[no_mangle]
pub unsafe extern "C" fn statvfs(path: *const c_char, v: *mut libc::statvfs) -> c_int {
    let mut s: libc::statfs = core::mem::zeroed();
    let r = crate::calls::statfs(path, &raw mut s);
    if r == 0 {
        to_statvfs(&s, v);
    }
    r
}

#[no_mangle]
pub unsafe extern "C" fn fstatvfs(fd: c_int, v: *mut libc::statvfs) -> c_int {
    let mut s: libc::statfs = core::mem::zeroed();
    let r = crate::calls::fstatfs(fd, &raw mut s);
    if r == 0 {
        to_statvfs(&s, v);
    }
    r
}

#[no_mangle]
pub unsafe extern "C" fn faccessat(
    dir: c_int,
    path: *const c_char,
    mode: c_int,
    flags: c_int,
) -> c_int {
    if flags == 0 {
        return check(sys!(libc::SYS_faccessat, dir, path, mode)) as c_int;
    }
    check(sys!(libc::SYS_faccessat2, dir, path, mode, flags)) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn euidaccess(path: *const c_char, mode: c_int) -> c_int {
    faccessat(libc::AT_FDCWD, path, mode, libc::AT_EACCESS)
}

#[no_mangle]
pub unsafe extern "C" fn eaccess(path: *const c_char, mode: c_int) -> c_int {
    euidaccess(path, mode)
}

#[no_mangle]
pub unsafe extern "C" fn fchmodat(
    dir: c_int,
    path: *const c_char,
    mode: mode_t,
    flags: c_int,
) -> c_int {
    const SYS_FCHMODAT2: c_long = 452;
    if flags == 0 {
        return check(sys!(libc::SYS_fchmodat, dir, path, mode)) as c_int;
    }
    let r = sys!(SYS_FCHMODAT2, dir, path, mode, flags);
    if r != -(ENOSYS as isize) || flags != libc::AT_SYMLINK_NOFOLLOW {
        return check(r) as c_int;
    }
    // Linux before 6.6.
    let fd = sys!(
        libc::SYS_openat,
        dir,
        path,
        libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0
    );
    if fd < 0 {
        return check(fd) as c_int;
    }
    let mut st: libc::stat64 = core::mem::zeroed();
    let mut r = sys!(libc::SYS_fstat, fd, &raw mut st);
    if r == 0 {
        r = if st.st_mode & libc::S_IFMT == libc::S_IFLNK {
            -(EOPNOTSUPP as isize)
        } else {
            let mut p = Line::new();
            let _ = core::fmt::write(&mut p, format_args!("/proc/self/fd/{fd}"));
            sys!(libc::SYS_chmod, p.as_ptr(), mode)
        };
    }
    sys!(libc::SYS_close, fd);
    check(r) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn gethostname(name: *mut c_char, len: size_t) -> c_int {
    let mut u: libc::utsname = core::mem::zeroed();
    if crate::calls::uname(&raw mut u) < 0 {
        return -1;
    }
    let n = crate::mem::strlen(u.nodename.as_ptr()) + 1;
    crate::mem::memcpy(name.cast(), u.nodename.as_ptr().cast(), n.min(len));
    if n > len {
        fail(ENAMETOOLONG)
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn posix_openpt(flags: c_int) -> c_int {
    crate::calls::open(c"/dev/ptmx".as_ptr(), flags, 0)
}

/// `struct file_handle` and the like of new(er) headers need nothing here. This is for `memfd` and friends in C.
#[no_mangle]
pub unsafe extern "C" fn getdents64(fd: c_int, buffer: *mut c_void, n: size_t) -> isize {
    check(sys!(libc::SYS_getdents64, fd, buffer, n))
}
