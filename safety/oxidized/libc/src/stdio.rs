//! Streams, as far as anything needs them: `open_memstream()` for reports of the allocator, and unbuffered output.
//! Rust has its own, so nobody reads through these.
use crate::errno::{fail, get};
use crate::util::{sys, Line};
use core::ffi::{c_char, c_int, c_void, VaList};
use core::ptr::null_mut;

enum Kind {
    Descriptor(c_int),
    /// Where the caller wants the buffer and its length.
    Memory {
        p: *mut *mut c_char,
        len: *mut usize,
    },
}

pub struct Stream {
    kind: Kind,
    error: bool,
}

type File = *mut Stream;

#[expect(dead_code, reason = "only used through the three pointers")]
struct Standard([Stream; 3]);
// SAFETY: only `error` changes, and it only ever becomes true.
unsafe impl Sync for Standard {}

const fn standard(fd: c_int) -> Stream {
    Stream {
        kind: Kind::Descriptor(fd),
        error: false,
    }
}

static mut STANDARD: Standard = Standard([standard(0), standard(1), standard(2)]);
#[no_mangle]
pub static mut stdin: File = (&raw mut STANDARD).cast();
#[no_mangle]
pub static mut stdout: File = (&raw mut STANDARD).cast::<Stream>().wrapping_add(1);
#[no_mangle]
pub static mut stderr: File = (&raw mut STANDARD).cast::<Stream>().wrapping_add(2);

unsafe fn put(f: File, s: &[u8]) -> bool {
    let done = match (*f).kind {
        Kind::Descriptor(fd) => {
            let mut at = 0;
            loop {
                if at == s.len() {
                    break true;
                }
                match sys!(libc::SYS_write, fd, s.as_ptr().add(at), s.len() - at) {
                    r if r > 0 => at += r as usize,
                    r if r == -(libc::EINTR as isize) => {}
                    r => {
                        crate::errno::set(-r as c_int);
                        break false;
                    }
                }
            }
        }
        Kind::Memory { p, len } => {
            let new = crate::malloc::realloc((*p).cast(), *len + s.len() + 1).cast::<u8>();
            if !new.is_null() {
                new.add(*len).copy_from_nonoverlapping(s.as_ptr(), s.len());
                *len += s.len();
                *new.add(*len) = 0;
                *p = new.cast();
            }
            !new.is_null()
        }
    };
    (*f).error |= !done;
    done
}

pub unsafe fn print(f: *mut c_void, format: *const c_char, args: VaList<'_>) -> c_int {
    let mut p = null_mut();
    let n = crate::printf::vasprintf(&raw mut p, format, args);
    if n < 0 {
        return n;
    }
    let done = put(f.cast(), core::slice::from_raw_parts(p.cast(), n as usize));
    crate::malloc::free(p.cast());
    if done {
        n
    } else {
        -1
    }
}

/// Nothing is kept back.
pub fn flush_all() {}

unsafe fn new(kind: Kind) -> File {
    let f = crate::malloc::malloc(size_of::<Stream>()).cast::<Stream>();
    if !f.is_null() {
        f.write(Stream { kind, error: false });
    }
    f
}

#[no_mangle]
pub unsafe extern "C" fn open_memstream(p: *mut *mut c_char, len: *mut usize) -> File {
    *p = crate::malloc::calloc(1, 1).cast();
    *len = 0;
    if (*p).is_null() {
        return null_mut();
    }
    new(Kind::Memory { p, len })
}

#[no_mangle]
pub unsafe extern "C" fn fdopen(fd: c_int, _mode: *const c_char) -> File {
    new(Kind::Descriptor(fd))
}

#[no_mangle]
pub unsafe extern "C" fn fclose(f: File) -> c_int {
    let r = match (*f).kind {
        Kind::Descriptor(fd) => crate::calls::close(fd),
        Kind::Memory { .. } => 0,
    };
    crate::malloc::free(f.cast());
    r
}

#[no_mangle]
pub extern "C" fn fflush(_f: File) -> c_int {
    0
}

#[no_mangle]
pub unsafe extern "C" fn ferror(f: File) -> c_int {
    c_int::from((*f).error)
}

#[no_mangle]
pub unsafe extern "C" fn fileno(f: File) -> c_int {
    match (*f).kind {
        Kind::Descriptor(fd) => fd,
        Kind::Memory { .. } => fail(libc::EBADF),
    }
}

#[no_mangle]
pub unsafe extern "C" fn fwrite(p: *const c_void, size: usize, n: usize, f: File) -> usize {
    let Some(len) = size.checked_mul(n) else {
        return 0;
    };
    if put(f, core::slice::from_raw_parts(p.cast(), len)) {
        n
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn fputs(s: *const c_char, f: File) -> c_int {
    if put(f, crate::util::bytes(s)) {
        1
    } else {
        -1
    }
}

#[no_mangle]
pub unsafe extern "C" fn puts(s: *const c_char) -> c_int {
    fputs(s, stdout).min(fputs(c"\n".as_ptr(), stdout))
}

#[no_mangle]
pub unsafe extern "C" fn fputc(c: c_int, f: File) -> c_int {
    if put(f, &[c as u8]) {
        c_int::from(c as u8)
    } else {
        -1
    }
}

#[no_mangle]
pub unsafe extern "C" fn perror(s: *const c_char) {
    let mut line = Line::new();
    if !s.is_null() && *s != 0 {
        line.push(crate::util::bytes(s));
        line.push(b": ");
    }
    describe(get(), &mut line);
    line.push(b"\n");
    line.write_to(2);
}

/// The allocator's state in the form of glibc's report, for `systemd-analyze malloc` and the like.
#[no_mangle]
pub unsafe extern "C" fn malloc_info(options: c_int, f: File) -> c_int {
    if options != 0 {
        return fail(libc::EINVAL);
    }
    let (arena, used, mappings, mapped) = crate::malloc::statistics();
    let mut line = Line::new();
    let _ = core::fmt::write(
        &mut line,
        format_args!(
            "<malloc version=\"1\">\n<total type=\"rest\" count=\"1\" size=\"{}\"/>\n<total type=\"mmap\" count=\"{mappings}\" size=\"{mapped}\"/>\n\
             <system type=\"current\" size=\"{arena}\"/>\n<system type=\"max\" size=\"{arena}\"/>\n\
             <aspace type=\"total\" size=\"{arena}\"/>\n<aspace type=\"mprotect\" size=\"{arena}\"/>\n</malloc>\n",
            arena - used
        ),
    );
    if put(f, line.as_bytes()) {
        0
    } else {
        -1
    }
}

#[no_mangle]
pub unsafe extern "C" fn __assert_fail(
    what: *const c_char,
    file: *const c_char,
    line: core::ffi::c_uint,
    function: *const c_char,
) -> ! {
    let mut text = Line::new();
    text.push(crate::util::bytes(file));
    let _ = core::fmt::write(&mut text, format_args!(":{line}: "));
    if !function.is_null() {
        text.push(crate::util::bytes(function));
        text.push(b": ");
    }
    text.push(b"Assertion `");
    text.push(crate::util::bytes(what));
    text.push(b"' failed.\n");
    text.write_to(2);
    crate::process::die()
}

pub fn describe(e: c_int, line: &mut Line) {
    match usize::try_from(e)
        .ok()
        .and_then(|i| ERRORS.get(i))
        .filter(|s| !s.is_empty())
    {
        Some(s) => line.push(s.as_bytes()),
        None => drop(core::fmt::write(line, format_args!("Unknown error {e}"))),
    }
}

#[no_mangle]
pub unsafe extern "C" fn __xpg_strerror_r(e: c_int, p: *mut c_char, n: usize) -> c_int {
    let mut line = Line::new();
    describe(e, &mut line);
    if n > 0 {
        let k = line.len.min(n - 1);
        p.cast::<u8>()
            .copy_from_nonoverlapping(line.bytes.as_ptr(), k);
        *p.add(k) = 0;
    }
    let known = usize::try_from(e).is_ok_and(|i| ERRORS.get(i).is_some_and(|s| !s.is_empty()));
    if !known {
        libc::EINVAL
    } else if line.len >= n {
        libc::ERANGE
    } else {
        0
    }
}

/// What glibc says, since people and scripts look for these texts. Empty ones are numbers that are not in use.
#[rustfmt::skip]
static ERRORS: [&str; 135] = [
    "Success",
    "Operation not permitted",
    "No such file or directory",
    "No such process",
    "Interrupted system call",
    "Input/output error",
    "No such device or address",
    "Argument list too long",
    "Exec format error",
    "Bad file descriptor",
    "No child processes",
    "Resource temporarily unavailable",
    "Cannot allocate memory",
    "Permission denied",
    "Bad address",
    "Block device required",
    "Device or resource busy",
    "File exists",
    "Invalid cross-device link",
    "No such device",
    "Not a directory",
    "Is a directory",
    "Invalid argument",
    "Too many open files in system",
    "Too many open files",
    "Inappropriate ioctl for device",
    "Text file busy",
    "File too large",
    "No space left on device",
    "Illegal seek",
    "Read-only file system",
    "Too many links",
    "Broken pipe",
    "Numerical argument out of domain",
    "Numerical result out of range",
    "Resource deadlock avoided",
    "File name too long",
    "No locks available",
    "Function not implemented",
    "Directory not empty",
    "Too many levels of symbolic links",
    "",
    "No message of desired type",
    "Identifier removed",
    "Channel number out of range",
    "Level 2 not synchronized",
    "Level 3 halted",
    "Level 3 reset",
    "Link number out of range",
    "Protocol driver not attached",
    "No CSI structure available",
    "Level 2 halted",
    "Invalid exchange",
    "Invalid request descriptor",
    "Exchange full",
    "No anode",
    "Invalid request code",
    "Invalid slot",
    "",
    "Bad font file format",
    "Device not a stream",
    "No data available",
    "Timer expired",
    "Out of streams resources",
    "Machine is not on the network",
    "Package not installed",
    "Object is remote",
    "Link has been severed",
    "Advertise error",
    "Srmount error",
    "Communication error on send",
    "Protocol error",
    "Multihop attempted",
    "RFS specific error",
    "Bad message",
    "Value too large for defined data type",
    "Name not unique on network",
    "File descriptor in bad state",
    "Remote address changed",
    "Can not access a needed shared library",
    "Accessing a corrupted shared library",
    ".lib section in a.out corrupted",
    "Attempting to link in too many shared libraries",
    "Cannot exec a shared library directly",
    "Invalid or incomplete multibyte or wide character",
    "Interrupted system call should be restarted",
    "Streams pipe error",
    "Too many users",
    "Socket operation on non-socket",
    "Destination address required",
    "Message too long",
    "Protocol wrong type for socket",
    "Protocol not available",
    "Protocol not supported",
    "Socket type not supported",
    "Operation not supported",
    "Protocol family not supported",
    "Address family not supported by protocol",
    "Address already in use",
    "Cannot assign requested address",
    "Network is down",
    "Network is unreachable",
    "Network dropped connection on reset",
    "Software caused connection abort",
    "Connection reset by peer",
    "No buffer space available",
    "Transport endpoint is already connected",
    "Transport endpoint is not connected",
    "Cannot send after transport endpoint shutdown",
    "Too many references: cannot splice",
    "Connection timed out",
    "Connection refused",
    "Host is down",
    "No route to host",
    "Operation already in progress",
    "Operation now in progress",
    "Stale file handle",
    "Structure needs cleaning",
    "Not a XENIX named type file",
    "No XENIX semaphores available",
    "Is a named type file",
    "Remote I/O error",
    "Disk quota exceeded",
    "No medium found",
    "Wrong medium type",
    "Operation canceled",
    "Required key not available",
    "Key has expired",
    "Key has been revoked",
    "Key was rejected by service",
    "Owner died",
    "State not recoverable",
    "Operation not possible due to RF-kill",
    "Memory page has hardware error",
    "Inappropriate file type or format",
];
