use crate::string_util::{GLOB_CHARS, chars_intersect, strcspn};
use crate::{Errno, Result};
use libc::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};

pub const GLOB_NOSORT: c_int = libc::GLOB_NOSORT;
pub const GLOB_BRACE: c_int = libc::GLOB_BRACE;
const GLOB_ALTDIRFUNC: c_int = 1 << 9;

pub type OpenDirFunc = unsafe extern "C" fn(*const c_char) -> *mut c_void;

/// glibc's glob_t; libc hides the callback members.
#[repr(C)]
struct GlobT {
    gl_pathc: libc::size_t,
    gl_pathv: *mut *mut c_char,
    gl_offs: libc::size_t,
    gl_flags: c_int,
    gl_closedir: unsafe extern "C" fn(*mut c_void),
    gl_readdir: unsafe extern "C" fn(*mut c_void) -> *mut libc::dirent,
    gl_opendir: OpenDirFunc,
    gl_lstat: unsafe extern "C" fn(*const c_char, *mut libc::stat) -> c_int,
    gl_stat: unsafe extern "C" fn(*const c_char, *mut libc::stat) -> c_int,
}

unsafe extern "C" fn closedir_wrapper(d: *mut c_void) {
    // SAFETY: glob() passes what gl_opendir returned.
    unsafe { libc::closedir(d.cast()) };
}

unsafe extern "C" fn opendir_wrapper(p: *const c_char) -> *mut c_void {
    // SAFETY: glob() passes a NUL-terminated string.
    unsafe { libc::opendir(p).cast() }
}

unsafe extern "C" fn readdir_no_dot(d: *mut c_void) -> *mut libc::dirent {
    loop {
        // SAFETY: glob() passes what gl_opendir returned.
        let de = unsafe { libc::readdir(d.cast()) };
        if de.is_null() {
            return de;
        }
        // SAFETY: the entry stays valid until the next call for this directory. It may be shorter
        // than the structure, hence no reference to it.
        let name = unsafe { &raw const (*de).d_name };
        // SAFETY: the name of an entry is terminated.
        let name = unsafe { CStr::from_ptr(name.cast()) };
        if !matches!(name.to_bytes(), b"." | b"..") {
            return de;
        }
    }
}

/// glob() that never returns `.` and `..` entries. No match is `ENOENT`.
pub fn safe_glob_full(
    path: &str,
    flags: c_int,
    opendir: Option<OpenDirFunc>,
) -> Result<Vec<String>> {
    let c = CString::new(path).map_err(|_e| Errno::EINVAL)?;
    let mut g = GlobT {
        gl_pathc: 0,
        gl_pathv: std::ptr::null_mut(),
        gl_offs: 0,
        gl_flags: 0,
        gl_closedir: closedir_wrapper,
        gl_readdir: readdir_no_dot,
        gl_opendir: opendir.unwrap_or(opendir_wrapper),
        gl_lstat: libc::lstat,
        gl_stat: libc::stat,
    };
    Errno::clear();
    let p = (&raw mut g).cast::<libc::glob_t>();
    // SAFETY: GlobT has glibc's layout, with all the callbacks set, and the pattern is terminated.
    let r = unsafe { libc::glob(c.as_ptr(), flags | GLOB_ALTDIRFUNC, None, p) };
    let errno = Errno::last_raw();
    let mut paths = Vec::new();
    if r == 0 && !g.gl_pathv.is_null() {
        let first = g.gl_pathv.wrapping_add(g.gl_offs);
        // SAFETY: glob() succeeded, so there are this many pointers after the reserved ones.
        let found = unsafe { std::slice::from_raw_parts(first, g.gl_pathc) };
        for s in found {
            // SAFETY: one of glob()'s strings, which live until globfree().
            let s = unsafe { CStr::from_ptr(*s) };
            // A path that is not UTF-8 cannot be named in configuration either.
            if let Ok(s) = s.to_str() {
                paths.push(s.to_owned());
            }
        }
    }
    // SAFETY: glob() filled it, also on failure, and the paths have been copied.
    unsafe { libc::globfree(p) };
    match r {
        0 if paths.is_empty() => Err(Errno::ENOENT),
        0 => Ok(paths),
        libc::GLOB_NOMATCH => Err(Errno::ENOENT),
        libc::GLOB_NOSPACE => Err(Errno::ENOMEM),
        _ => Err(if errno > 0 {
            Errno::from_raw(errno)
        } else {
            Errno::EIO
        }),
    }
}

pub fn safe_glob(path: &str, flags: c_int) -> Result<Vec<String>> {
    safe_glob_full(path, flags, None)
}

pub fn glob_first(path: &str) -> Result<Option<String>> {
    match safe_glob(path, GLOB_NOSORT | GLOB_BRACE) {
        Ok(v) => Ok(v.into_iter().next()),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn glob_exists(path: &str) -> Result<bool> {
    Ok(glob_first(path)?.is_some())
}

pub fn glob_extend(strv: &mut Vec<String>, path: &str, flags: c_int) -> Result {
    strv.extend(safe_glob(path, GLOB_NOSORT | GLOB_BRACE | flags)?);
    Ok(())
}

/// The leading directories without glob characters; `ENOENT` if there are none.
pub fn glob_non_glob_prefix(path: &str) -> Result<&str> {
    let mut n = strcspn(path, GLOB_CHARS);
    if n < path.len() {
        n = path[..n].rfind('/').map_or(0, |i| i + 1);
    }
    if n == 0 {
        Err(Errno::ENOENT)
    } else {
        Ok(&path[..n])
    }
}

pub fn string_is_glob(p: &str) -> bool {
    chars_intersect(p, GLOB_CHARS)
}

/// A pattern fnmatch() fails to process does not match.
pub fn fnmatch(pattern: &str, s: &str, flags: c_int) -> bool {
    let (Ok(pattern), Ok(s)) = (CString::new(pattern), CString::new(s)) else {
        return false;
    };
    // SAFETY: two NUL-terminated strings.
    unsafe { libc::fnmatch(pattern.as_ptr(), s.as_ptr(), flags) == 0 }
}

#[cfg(test)]
#[path = "tests/glob_util.rs"]
mod tests;
