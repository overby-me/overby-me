//! For a build without a C library: modules of PAM in C cannot be loaded then. The same program is there with one, as `systemd-executor-c`, and starts from
//! the beginning in our place. See docs/ARCHITECTURE.md.

// Who users are, also those of DynamicUser= and systemd-homed. Nothing loads this module here.
use nss_systemd as _;

use std::ffi::{CStr, CString, OsString, c_char, c_int, c_void};
use std::io::Seek;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;

use sd_basic::config::SYSTEMD_EXECUTOR_BINARY_PATH;
use sd_basic::errno::errno_of;
use sd_basic::fd_util::fd_cloexec;
use sd_basic::pam_util::{PAM_CONV_ERR, PamConv, PamMessage, PamResponse};
use sd_basic::{Errno, Result, const_concat, const_cstr, log_error_errno};
use sd_pam::Transaction;

const WITH_C_LIBRARY: &str = const_concat!(SYSTEMD_EXECUTOR_BINARY_PATH, "-c");

unsafe extern "C" fn no_conversation(
    _n: c_int,
    _message: *const *const PamMessage,
    _response: *mut *mut PamResponse,
    _data: *mut c_void,
) -> c_int {
    PAM_CONV_ERR
}

fn is_ours(service: &CStr) -> bool {
    let conversation = PamConv {
        conv: Some(no_conversation),
        appdata_ptr: std::ptr::null_mut(),
    };
    // SAFETY: the function takes no data. No module runs here in any case.
    let Ok(t) = (unsafe { Transaction::start(service, c"root", conversation) }) else {
        return false;
    };
    let ours = !t.needs_c_library();
    t.end(0);
    ours
}

/// Only returns if this program can do it. Nothing may have changed since it was executed.
pub fn execute_if_needed(argv: &[OsString], serialization: OwnedFd) -> Result<OwnedFd> {
    let file = std::fs::File::from(serialization);
    let mut text = Vec::new();
    // It is a memfd, which has no path to read from, and is read again by the other program.
    std::io::copy(&mut &file, &mut text)
        .and_then(|_| (&file).rewind())
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to read serialization"))?;
    let name = text
        .split(|c| *c == b'\n')
        .find_map(|l| l.strip_prefix(b"exec-context-pam-name="));
    let Some(name) = name.map(|n| CString::new(n).map_err(|_e| Errno::EINVAL)) else {
        return Ok(file.into());
    };
    if is_ours(&name?) {
        return Ok(file.into());
    }
    fd_cloexec(file.as_fd(), false)?;
    let args = argv
        .iter()
        .map(|a| CString::new(a.as_bytes()))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_e| Errno::EINVAL)?;
    let mut pointers: Vec<*const c_char> = args.iter().map(|a| a.as_ptr()).collect();
    pointers.push(std::ptr::null());
    // Not std::process::Command, which would change what happens with signals.
    // SAFETY: strings, and a list of them with NULL at the end.
    unsafe { libc::execv(const_cstr!(WITH_C_LIBRARY).as_ptr(), pointers.as_ptr()) };
    let e = Errno::last();
    Err(log_error_errno!(
        e,
        "Failed to execute {WITH_C_LIBRARY}, which can load modules of PAM"
    ))
}
