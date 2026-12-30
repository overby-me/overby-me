use crate::errno::fail;
use crate::util::bytes;
use core::ffi::{c_char, c_int};
use core::ptr::null_mut;
use libc::{EINVAL, ENOMEM};

// Names that glibc has twice. An alias has to be one: programs write to either.
core::arch::global_asm!(
    ".globl __environ, _environ, __progname, __progname_full",
    ".set __environ, environ",
    ".set _environ, environ",
    ".set __progname, program_invocation_short_name",
    ".set __progname_full, program_invocation_name",
);

#[no_mangle]
pub static mut environ: *mut *mut c_char = null_mut();
#[no_mangle]
pub static mut program_invocation_name: *mut c_char = null_mut();
#[no_mangle]
pub static mut program_invocation_short_name: *mut c_char = null_mut();

/// The array that setenv() has made, if `environ` still is that one. It may belong to the kernel or to the program.
static mut OURS: *mut *mut c_char = null_mut();
static mut ROOM: usize = 0;

pub unsafe fn start(argv: *mut *mut c_char, envp: *mut *mut c_char) {
    environ = envp;
    let name = *argv;
    if name.is_null() {
        program_invocation_name = c"".as_ptr().cast_mut();
        program_invocation_short_name = program_invocation_name;
        return;
    }
    program_invocation_name = name;
    let slash = crate::mem::strrchr(name, c_int::from(b'/'));
    program_invocation_short_name = if slash.is_null() { name } else { slash.add(1) };
}

/// Where the variable is in `environ`, or where its end is.
unsafe fn find(name: &[u8]) -> (usize, bool) {
    let mut i = 0;
    if environ.is_null() {
        return (0, false);
    }
    while !(*environ.add(i)).is_null() {
        if bytes(*environ.add(i))
            .strip_prefix(name)
            .is_some_and(|rest| rest.first() == Some(&b'='))
        {
            return (i, true);
        }
        i += 1;
    }
    (i, false)
}

#[no_mangle]
pub unsafe extern "C" fn getenv(name: *const c_char) -> *mut c_char {
    let name = bytes(name);
    if name.is_empty() {
        return null_mut();
    }
    match find(name) {
        (i, true) => (*environ.add(i)).add(name.len() + 1),
        _ => null_mut(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn secure_getenv(name: *const c_char) -> *mut c_char {
    if crate::start::aux(libc::AT_SECURE) != 0 {
        null_mut()
    } else {
        getenv(name)
    }
}

/// `entry` becomes part of the environment as it is. The one it takes the place of may still be in use and is not given back, like in glibc.
unsafe fn put(name: &[u8], entry: *mut c_char) -> c_int {
    let (i, there) = find(name);
    if there {
        *environ.add(i) = entry;
        return 0;
    }
    if environ != OURS || i + 2 > ROOM {
        let room = (i + 2).next_power_of_two().max(32);
        let new = crate::malloc::malloc(room * size_of::<*mut c_char>()).cast::<*mut c_char>();
        if new.is_null() {
            return fail(ENOMEM);
        }
        for k in 0..i {
            *new.add(k) = *environ.add(k);
        }
        if environ == OURS {
            crate::malloc::free(OURS.cast());
        }
        (environ, OURS, ROOM) = (new, new, room);
    }
    *environ.add(i) = entry;
    *environ.add(i + 1) = null_mut();
    0
}

#[no_mangle]
pub unsafe extern "C" fn setenv(
    name: *const c_char,
    value: *const c_char,
    overwrite: c_int,
) -> c_int {
    let name = if name.is_null() { b"" } else { bytes(name) };
    if name.is_empty() || name.contains(&b'=') {
        return fail(EINVAL);
    }
    if overwrite == 0 && find(name).1 {
        return 0;
    }
    let value = bytes(value);
    let entry = crate::malloc::malloc(name.len() + value.len() + 2).cast::<u8>();
    if entry.is_null() {
        return fail(ENOMEM);
    }
    entry.copy_from_nonoverlapping(name.as_ptr(), name.len());
    *entry.add(name.len()) = b'=';
    entry
        .add(name.len() + 1)
        .copy_from_nonoverlapping(value.as_ptr(), value.len());
    *entry.add(name.len() + 1 + value.len()) = 0;
    put(name, entry.cast())
}

#[no_mangle]
pub unsafe extern "C" fn putenv(entry: *mut c_char) -> c_int {
    let all = bytes(entry);
    match all.iter().position(|c| *c == b'=') {
        Some(n) => put(&all[..n], entry),
        None => unsetenv(entry),
    }
}

#[no_mangle]
pub unsafe extern "C" fn unsetenv(name: *const c_char) -> c_int {
    let name = if name.is_null() { b"" } else { bytes(name) };
    if name.is_empty() || name.contains(&b'=') {
        return fail(EINVAL);
    }
    while let (mut i, true) = find(name) {
        while !(*environ.add(i)).is_null() {
            *environ.add(i) = *environ.add(i + 1);
            i += 1;
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn clearenv() -> c_int {
    environ = null_mut();
    0
}
