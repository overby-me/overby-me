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
    /// What went wrong since the last fflush(). Whoever only looks there, or at fclose(), has to learn it as if we had kept the text until then.
    untold: c_int,
}

type File = *mut Stream;

#[expect(dead_code, reason = "only used through the three pointers")]
struct Standard([Stream; 3]);
// SAFETY: only what is known about errors changes, and it is no pointer.
unsafe impl Sync for Standard {}

const fn standard(fd: c_int) -> Stream {
    Stream {
        kind: Kind::Descriptor(fd),
        error: false,
        untold: 0,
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
    if !done {
        (*f).error = true;
        (*f).untold = get();
    }
    done
}

unsafe fn tell(f: File) -> c_int {
    match core::mem::take(&mut (*f).untold) {
        0 => 0,
        e => fail(e),
    }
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
        f.write(Stream {
            kind,
            error: false,
            untold: 0,
        });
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
    let closed = match (*f).kind {
        Kind::Descriptor(fd) => crate::calls::close(fd),
        Kind::Memory { .. } => 0,
    };
    let r = tell(f);
    crate::malloc::free(f.cast());
    if closed == 0 {
        r
    } else {
        closed
    }
}

#[no_mangle]
pub unsafe extern "C" fn fflush(f: File) -> c_int {
    if f.is_null() {
        tell(stdout) | tell(stderr)
    } else {
        tell(f)
    }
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
        .and_then(|i| crate::texts::ERRORS.get(i))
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
    let known = usize::try_from(e)
        .is_ok_and(|i| crate::texts::ERRORS.get(i).is_some_and(|s| !s.is_empty()));
    if !known {
        libc::EINVAL
    } else if line.len >= n {
        libc::ERANGE
    } else {
        0
    }
}
