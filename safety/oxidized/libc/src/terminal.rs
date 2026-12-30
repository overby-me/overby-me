use crate::errno::{check, fail};
use crate::util::{sys, Line};
use core::ffi::{c_char, c_int};
use core::ptr::null_mut;
use libc::{pid_t, speed_t, termios, EINVAL, ENOTTY, ERANGE};

/// The kernel's `struct termios`, which is shorter.
#[repr(C)]
struct Kernel {
    flags: [u32; 4],
    line: u8,
    cc: [u8; 19],
}

#[no_mangle]
pub unsafe extern "C" fn isatty(fd: c_int) -> c_int {
    let mut k = Kernel {
        flags: [0; 4],
        line: 0,
        cc: [0; 19],
    };
    c_int::from(check(sys!(libc::SYS_ioctl, fd, libc::TCGETS, &raw mut k)) == 0)
}

#[no_mangle]
pub unsafe extern "C" fn tcgetattr(fd: c_int, t: *mut termios) -> c_int {
    let mut k = Kernel {
        flags: [0; 4],
        line: 0,
        cc: [0; 19],
    };
    if check(sys!(libc::SYS_ioctl, fd, libc::TCGETS, &raw mut k)) < 0 {
        return -1;
    }
    crate::mem::memset(t.cast(), 0, size_of::<termios>());
    [(*t).c_iflag, (*t).c_oflag, (*t).c_cflag, (*t).c_lflag] = k.flags;
    (*t).c_line = k.line;
    (&mut (*t).c_cc)[..19].copy_from_slice(&k.cc);
    (*t).c_ospeed = k.flags[2] & SPEED;
    (*t).c_ispeed = (*t).c_ospeed;
    0
}

#[no_mangle]
pub unsafe extern "C" fn tcsetattr(fd: c_int, when: c_int, t: *const termios) -> c_int {
    if !(0..=2).contains(&when) {
        return fail(EINVAL);
    }
    let mut k = Kernel {
        flags: [(*t).c_iflag, (*t).c_oflag, (*t).c_cflag, (*t).c_lflag],
        line: (*t).c_line,
        cc: [0; 19],
    };
    k.cc.copy_from_slice(&(&(*t).c_cc)[..19]);
    check(sys!(
        libc::SYS_ioctl,
        fd,
        libc::TCSETS + when as u64,
        &raw const k
    )) as c_int
}

/// The speed is a code in the flags: `CBAUD`.
const SPEED: u32 = 0o010017;

#[no_mangle]
pub unsafe extern "C" fn cfgetospeed(t: *const termios) -> speed_t {
    (*t).c_cflag & SPEED
}

#[no_mangle]
pub unsafe extern "C" fn cfgetispeed(t: *const termios) -> speed_t {
    cfgetospeed(t)
}

#[no_mangle]
pub unsafe extern "C" fn cfsetospeed(t: *mut termios, speed: speed_t) -> c_int {
    if speed & !SPEED != 0 {
        return fail(EINVAL);
    }
    (*t).c_cflag = (*t).c_cflag & !SPEED | speed;
    ((*t).c_ospeed, (*t).c_ispeed) = (speed, speed);
    0
}

#[no_mangle]
pub unsafe extern "C" fn cfsetispeed(t: *mut termios, speed: speed_t) -> c_int {
    if speed == 0 {
        0
    } else {
        cfsetospeed(t, speed)
    }
}

#[no_mangle]
pub unsafe extern "C" fn cfsetspeed(t: *mut termios, speed: speed_t) -> c_int {
    cfsetospeed(t, speed)
}

#[no_mangle]
pub unsafe extern "C" fn cfmakeraw(t: *mut termios) {
    (*t).c_iflag &= !(libc::IGNBRK
        | libc::BRKINT
        | libc::PARMRK
        | libc::ISTRIP
        | libc::INLCR
        | libc::IGNCR
        | libc::ICRNL
        | libc::IXON);
    (*t).c_oflag &= !libc::OPOST;
    (*t).c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
    (*t).c_cflag = (*t).c_cflag & !(libc::CSIZE | libc::PARENB) | libc::CS8;
    (*t).c_cc[libc::VMIN] = 1;
    (*t).c_cc[libc::VTIME] = 0;
}

#[no_mangle]
pub unsafe extern "C" fn tcflush(fd: c_int, what: c_int) -> c_int {
    check(sys!(libc::SYS_ioctl, fd, libc::TCFLSH, what)) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn tcdrain(fd: c_int) -> c_int {
    check(sys!(libc::SYS_ioctl, fd, libc::TCSBRK, 1)) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn tcgetpgrp(fd: c_int) -> pid_t {
    let mut group: pid_t = 0;
    if check(sys!(libc::SYS_ioctl, fd, libc::TIOCGPGRP, &raw mut group)) < 0 {
        -1
    } else {
        group
    }
}

#[no_mangle]
pub unsafe extern "C" fn tcsetpgrp(fd: c_int, group: pid_t) -> c_int {
    check(sys!(libc::SYS_ioctl, fd, libc::TIOCSPGRP, &raw const group)) as c_int
}

#[no_mangle]
pub unsafe extern "C" fn tcgetsid(fd: c_int) -> pid_t {
    let mut session: pid_t = 0;
    if check(sys!(libc::SYS_ioctl, fd, libc::TIOCGSID, &raw mut session)) < 0 {
        -1
    } else {
        session
    }
}

/// The path of the terminal, if the name that the kernel gives us leads to it here: it may be from another namespace.
#[no_mangle]
pub unsafe extern "C" fn ttyname_r(fd: c_int, out: *mut c_char, size: usize) -> c_int {
    if isatty(fd) == 0 {
        return ENOTTY;
    }
    let mut link = Line::new();
    let _ = core::fmt::write(&mut link, format_args!("/proc/self/fd/{fd}"));
    let mut path = Line::new();
    let n = sys!(
        libc::SYS_readlink,
        link.as_ptr(),
        path.bytes.as_mut_ptr(),
        path.bytes.len() - 1
    );
    if n < 0 {
        return if n == -(libc::ENOENT as isize) {
            ENOTTY
        } else {
            -n as c_int
        };
    }
    path.len = n as usize;
    path.bytes[path.len] = 0;
    let (mut a, mut b): (libc::stat64, libc::stat64) = (core::mem::zeroed(), core::mem::zeroed());
    if crate::calls::fstat64(fd, &raw mut a) < 0
        || crate::calls::stat64(path.as_ptr(), &raw mut b) < 0
        || (a.st_rdev, a.st_ino, a.st_dev) != (b.st_rdev, b.st_ino, b.st_dev)
    {
        return libc::ENODEV;
    }
    if path.len >= size {
        return ERANGE;
    }
    crate::mem::memcpy(out.cast(), path.as_ptr().cast(), path.len + 1);
    0
}

#[no_mangle]
pub extern "C" fn grantpt(_fd: c_int) -> c_int {
    0
}

#[no_mangle]
pub unsafe extern "C" fn unlockpt(fd: c_int) -> c_int {
    let zero: c_int = 0;
    let r = check(sys!(libc::SYS_ioctl, fd, libc::TIOCSPTLCK, &raw const zero)) as c_int;
    if r < 0 && crate::errno::get() == ENOTTY {
        return fail(EINVAL);
    }
    r
}

#[no_mangle]
pub unsafe extern "C" fn ptsname_r(fd: c_int, out: *mut c_char, size: usize) -> c_int {
    let mut n: core::ffi::c_uint = 0;
    let r = sys!(libc::SYS_ioctl, fd, libc::TIOCGPTN, &raw mut n);
    if r < 0 {
        crate::errno::set(-r as c_int);
        return -r as c_int;
    }
    let mut path = Line::new();
    let _ = core::fmt::write(&mut path, format_args!("/dev/pts/{n}"));
    if path.len >= size {
        crate::errno::set(ERANGE);
        return ERANGE;
    }
    crate::mem::memcpy(out.cast(), path.as_ptr().cast(), path.len + 1);
    0
}

/// Who has logged in on our terminal, by the kernel's record of the session.
#[no_mangle]
pub unsafe extern "C" fn getlogin() -> *mut c_char {
    static mut NAME: [u8; 256] = [0; 256];
    let Some(file) = crate::util::File::read(c"/proc/self/loginuid".as_ptr(), 64) else {
        return null_mut();
    };
    let uid = crate::util::number(file.as_bytes().trim_ascii())
        .and_then(|n| u32::try_from(n).ok())
        .filter(|u| *u != u32::MAX);
    let Some(uid) = uid else {
        crate::errno::set(libc::ENXIO);
        return null_mut();
    };
    let mut pw: libc::passwd = core::mem::zeroed();
    let mut found = null_mut();
    let mut buffer = [0 as c_char; 4096];
    if crate::passwd::getpwuid_r(
        uid,
        &raw mut pw,
        buffer.as_mut_ptr(),
        buffer.len(),
        &raw mut found,
    ) != 0
        || found.is_null()
    {
        crate::errno::set(libc::ENXIO);
        return null_mut();
    }
    let n = crate::mem::strlen(pw.pw_name);
    if n >= 256 {
        return null_mut();
    }
    crate::mem::memcpy((&raw mut NAME).cast(), pw.pw_name.cast(), n + 1);
    (&raw mut NAME).cast()
}

#[no_mangle]
pub unsafe extern "C" fn openpty(
    controller: *mut c_int,
    terminal: *mut c_int,
    name: *mut c_char,
    t: *const termios,
    size: *const libc::winsize,
) -> c_int {
    let flags = libc::O_RDWR | libc::O_NOCTTY;
    let m = crate::fs::posix_openpt(flags);
    if m < 0 {
        return -1;
    }
    let s = if unlockpt(m) < 0 {
        -1
    } else {
        check(sys!(libc::SYS_ioctl, m, libc::TIOCGPTPEER, flags)) as c_int
    };
    if s < 0 {
        let e = crate::errno::get();
        crate::calls::close(m);
        return fail(e);
    }
    if !t.is_null() {
        tcsetattr(s, libc::TCSAFLUSH, t);
    }
    if !size.is_null() {
        sys!(libc::SYS_ioctl, s, libc::TIOCSWINSZ, size);
    }
    if !name.is_null() {
        // The caller cannot say how much room there is. This many are always enough.
        ptsname_r(m, name, 20);
    }
    (*controller, *terminal) = (m, s);
    0
}
