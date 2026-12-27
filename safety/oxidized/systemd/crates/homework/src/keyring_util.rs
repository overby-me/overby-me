//! The kernel's keyrings, `src/basic/keyring-util.c` and the system calls.

use std::ffi::{CString, c_long};

use sd_basic::{Errno, Result, log_debug_errno};

pub use sd_basic::ask_password_api::keyring_read;

pub const KEY_SPEC_THREAD_KEYRING: i32 = libc::KEY_SPEC_THREAD_KEYRING;
pub const KEY_SPEC_SESSION_KEYRING: i32 = libc::KEY_SPEC_SESSION_KEYRING;
pub const KEY_SPEC_USER_KEYRING: i32 = libc::KEY_SPEC_USER_KEYRING;

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_e| Errno::EINVAL)
}

pub fn add_key(kind: &str, description: &str, payload: &[u8], keyring: i32) -> Result<i32> {
    let (kind, description) = (cstring(kind)?, cstring(description)?);
    // SAFETY: strings, and a buffer with its size.
    let r = unsafe {
        libc::syscall(
            libc::SYS_add_key,
            kind.as_ptr(),
            description.as_ptr(),
            payload.as_ptr(),
            payload.len(),
            keyring,
        )
    };
    Errno::result(r).map(|serial| serial as i32)
}

pub fn request_key(kind: &str, description: &str) -> Result<i32> {
    let (kind, description) = (cstring(kind)?, cstring(description)?);
    let none = std::ptr::null::<libc::c_char>();
    // SAFETY: strings or NULL.
    let r = unsafe {
        libc::syscall(
            libc::SYS_request_key,
            kind.as_ptr(),
            description.as_ptr(),
            none,
            0,
        )
    };
    Errno::result(r).map(|serial| serial as i32)
}

pub fn keyctl_unlink(serial: i32, keyring: i32) -> Result {
    // SAFETY: integers only.
    let r = unsafe { libc::syscall(libc::SYS_keyctl, libc::KEYCTL_UNLINK, serial, keyring, 0, 0) };
    Errno::result(r).map(drop)
}

pub fn keyctl_search(keyring: i32, kind: &str, description: &str) -> Result<i32> {
    let (kind, description) = (cstring(kind)?, cstring(description)?);
    // SAFETY: integers and strings.
    let r = unsafe {
        libc::syscall(
            libc::SYS_keyctl,
            libc::KEYCTL_SEARCH,
            keyring,
            kind.as_ptr(),
            description.as_ptr(),
            0,
        )
    };
    Errno::result(r).map(|serial| serial as i32)
}

/// Type, owner, permissions and at the end the description, separated by semicolons.
pub fn keyring_describe(serial: i32) -> Result<String> {
    let mut buf = vec![0_u8; 64];
    loop {
        // SAFETY: the buffer comes with its size.
        let r: c_long = unsafe {
            libc::syscall(
                libc::SYS_keyctl,
                libc::KEYCTL_DESCRIBE,
                serial,
                buf.as_mut_ptr(),
                buf.len(),
                0,
            )
        };
        let n = Errno::result(r)
            .map_err(|e| log_debug_errno!(e, "Failed to describe key id {serial}"))?
            as usize;
        if n <= buf.len() {
            // The kernel counts the final NUL.
            buf.truncate(n - 1);
            return String::from_utf8(buf).map_err(|_e| Errno::EINVAL);
        }
        buf.resize(n, 0);
    }
}
