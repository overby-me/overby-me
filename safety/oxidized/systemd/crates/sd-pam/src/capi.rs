//! The functions that libpam exports, all of `libpam.map`. From `pam_item.c`, `pam_env.c`, `pam_data.c`,
//! `pam_vprompt.c`, `pam_syslog.c` and `pam_get_authtok.c`. Those with `modutil` in their name are in `modutil`.
//!
//! All of them take the handle that a module was called with, and strings and pointers as `pam_modules.h` and `pam_ext.h` say.
#![allow(
    clippy::missing_safety_doc,
    clippy::multiple_unsafe_ops_per_block,
    reason = "whatever a function does with its arguments is allowed by the same promise of its caller, which is in the manual pages of libpam"
)]

use std::ffi::{CStr, CString, OsStr, VaList, c_char, c_int, c_uint, c_void};
use std::os::unix::ffi::OsStrExt;
use std::ptr;

use sd_basic::Errno;
use sd_basic::log::{LOG_CRIT, LOG_ERR};
use sd_basic::pam_util::*;

use crate::Directories;
use crate::dispatch::{Choice, dispatch};
use crate::handle::{Answer, Handle, free_string, log_without_handle};
pub use crate::modutil::*;

unsafe extern "C" {
    fn vasprintf(strp: *mut *mut c_char, format: *const c_char, ap: VaList<'_>) -> c_int;
}

/// All of them, for modules in Rust that are linked in. This also keeps them in the program: the linker would drop what only modules in C use.
pub static OURS: LibPam = LibPam {
    pam_get_authtok_noverify,
    pam_get_authtok_verify,
    pam_get_data,
    pam_get_item,
    pam_get_user,
    pam_getenv,
    pam_prompt,
    pam_putenv,
    pam_set_data,
    pam_set_item,
    pam_strerror,
    pam_syslog,
};

/// NULL if there is no memory.
pub(crate) fn strdup(s: &[u8]) -> *mut c_char {
    // SAFETY: a size that is not 0.
    let p = unsafe { libc::malloc(s.len() + 1) }.cast::<u8>();
    if !p.is_null() {
        // SAFETY: there is room for the string and the NUL byte.
        unsafe {
            ptr::copy_nonoverlapping(s.as_ptr(), p, s.len());
            p.add(s.len()).write(0);
        }
    }
    p.cast()
}

/// Text from a format, `None` without memory. `%m` is the error that the caller had.
unsafe fn format(errno: Errno, format: *const c_char, args: VaList<'_>) -> Option<CString> {
    let mut p = ptr::null_mut();
    Errno::set_raw(errno as c_int);
    // SAFETY: the caller has a format and what it wants.
    if unsafe { vasprintf(&raw mut p, format, args) } < 0 || p.is_null() {
        return None;
    }
    // SAFETY: a string from malloc(), which is ours.
    let text = unsafe { CStr::from_ptr(p) }.to_owned();
    // SAFETY: as above.
    unsafe { free_string(p) };
    Some(text)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_set_item(
    pamh: *mut PamHandle,
    item_type: c_int,
    item: *const c_void,
) -> c_int {
    // SAFETY: up to the module.
    unsafe {
        let Some(handle) = Handle::from_ptr(pamh, "pam_set_item") else {
            return PAM_SYSTEM_ERR;
        };
        handle.set_item(item_type, item)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_get_item(
    pamh: *const PamHandle,
    item_type: c_int,
    item: *mut *const c_void,
) -> c_int {
    // SAFETY: up to the module.
    unsafe {
        let Some(handle) = Handle::from_ptr(pamh, "pam_get_item") else {
            return PAM_SYSTEM_ERR;
        };
        if item.is_null() {
            handle.log(LOG_ERR, "pam_get_item: nowhere to place requested item");
            return PAM_PERM_DENIED;
        }
        put(item, handle.item(item_type))
    }
}

/// Stores the pointer, or NULL if there is an error.
unsafe fn put<T>(to: *mut *const T, r: Result<*const T, c_int>) -> c_int {
    // SAFETY: up to the caller.
    unsafe { to.write(r.unwrap_or(ptr::null())) };
    r.err().unwrap_or(PAM_SUCCESS)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_get_user(
    pamh: *mut PamHandle,
    user: *mut *const c_char,
    prompt: *const c_char,
) -> c_int {
    // SAFETY: up to the module.
    unsafe {
        let Some(handle) = Handle::from_ptr(pamh, "pam_get_user") else {
            return PAM_SYSTEM_ERR;
        };
        if user.is_null() {
            handle.log(LOG_ERR, "pam_get_user: nowhere to record username");
            return PAM_SYSTEM_ERR;
        }
        user.write(ptr::null());
        put(user, handle.user(opt_str(prompt)))
    }
}

unsafe fn opt_str<'a>(s: *const c_char) -> Option<&'a CStr> {
    // SAFETY: the caller has a string or NULL.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_putenv(pamh: *mut PamHandle, name_value: *const c_char) -> c_int {
    // SAFETY: up to the module.
    unsafe {
        let Some(handle) = Handle::from_ptr(pamh, "pam_putenv") else {
            return PAM_ABORT;
        };
        match opt_str(name_value) {
            Some(assignment) => handle.putenv(assignment),
            None => {
                handle.log(LOG_ERR, "pam_putenv: no variable indicated");
                PAM_PERM_DENIED
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_getenv(pamh: *mut PamHandle, name: *const c_char) -> *const c_char {
    // SAFETY: up to the module.
    unsafe {
        let Some(handle) = Handle::from_ptr(pamh, "pam_getenv") else {
            return ptr::null();
        };
        match opt_str(name) {
            Some(name) => handle.getenv(name),
            None => {
                handle.log(LOG_ERR, "pam_getenv: no variable indicated");
                ptr::null()
            }
        }
    }
}

/// The caller frees the list and the strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_getenvlist(pamh: *mut PamHandle) -> *mut *mut c_char {
    // SAFETY: up to the module.
    let Some(handle) = (unsafe { Handle::from_ptr(pamh, "pam_getenvlist") }) else {
        return ptr::null_mut();
    };
    let environment = handle.environment();
    // SAFETY: all zeroes is a list without entries.
    let list = unsafe { libc::calloc(environment.len() + 1, size_of::<*mut c_char>()) };
    let list = list.cast::<*mut c_char>();
    if list.is_null() {
        return list;
    }
    for (i, variable) in environment.iter().enumerate() {
        let copy = strdup(variable);
        // SAFETY: there is an entry for each variable, and one more.
        unsafe { list.add(i).write(copy) };
        if copy.is_null() {
            for done in 0..i {
                // SAFETY: a string from strdup().
                unsafe { free_string(list.add(done).read()) };
            }
            // SAFETY: from calloc().
            unsafe { libc::free(list.cast()) };
            return ptr::null_mut();
        }
    }
    list
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_strerror(_pamh: *mut PamHandle, errnum: c_int) -> *const c_char {
    crate::handle::strerror_c(errnum).as_ptr()
}

/// Only counts for the functions that we do not have.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_fail_delay(pamh: *mut PamHandle, _usec: c_uint) -> c_int {
    // SAFETY: up to the module.
    match unsafe { Handle::from_ptr(pamh, "pam_fail_delay") } {
        Some(_) => PAM_SUCCESS,
        None => PAM_SYSTEM_ERR,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_set_data(
    pamh: *mut PamHandle,
    module_data_name: *const c_char,
    data: *mut c_void,
    cleanup: Option<PamCleanup>,
) -> c_int {
    // SAFETY: up to the module.
    unsafe {
        let handle = Handle::from_ptr(pamh, "pam_set_data");
        let (Some(handle), Some(name)) = (handle, opt_str(module_data_name)) else {
            return PAM_SYSTEM_ERR;
        };
        handle.set_data(name, data, cleanup)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_get_data(
    pamh: *const PamHandle,
    module_data_name: *const c_char,
    data: *mut *const c_void,
) -> c_int {
    // SAFETY: up to the module.
    unsafe {
        let handle = Handle::from_ptr(pamh, "pam_get_data");
        let (Some(handle), Some(name)) = (handle, opt_str(module_data_name)) else {
            return PAM_SYSTEM_ERR;
        };
        match handle.data(name) {
            Ok(p) => {
                data.write(p);
                PAM_SUCCESS
            }
            // What was there stays, as in C.
            Err(e) => e,
        }
    }
}

unsafe fn log(pamh: *const PamHandle, priority: c_int, fmt: *const c_char, args: VaList<'_>) {
    // First of all, for `%m`.
    let errno = Errno::last();
    // SAFETY: up to the caller.
    let Some(text) = (unsafe { format(errno, fmt, args) }) else {
        return log_without_handle(LOG_ERR, "vasprintf: out of memory");
    };
    // SAFETY: up to the caller.
    match unsafe { pamh.cast::<Handle>().as_ref() } {
        Some(handle) => handle.log_bytes(priority, text.to_bytes()),
        None => log_without_handle(priority, &text.to_string_lossy()),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_vsyslog(
    pamh: *const PamHandle,
    priority: c_int,
    fmt: *const c_char,
    args: VaList<'_>,
) {
    // SAFETY: up to the module.
    unsafe { log(pamh, priority, fmt, args) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_syslog(
    pamh: *const PamHandle,
    priority: c_int,
    fmt: *const c_char,
    args: ...
) {
    // SAFETY: up to the module.
    unsafe { log(pamh, priority, fmt, args) };
}

/// Shows a text or asks for something.
fn prompt(handle: &Handle, style: c_int, text: &CStr) -> (c_int, Option<Answer>) {
    let (r, answer) = handle.converse(style, text);
    if r != PAM_SUCCESS {
        let message = if handle.can_converse() {
            "conversation failed"
        } else {
            "no conversation function"
        };
        handle.log(LOG_ERR, message);
    }
    (r, answer.map(Answer))
}

/// Nobody has to answer.
pub(crate) fn say(handle: &Handle, style: c_int, text: &CStr) {
    prompt(handle, style, text);
}

unsafe fn vprompt(
    pamh: *mut PamHandle,
    style: c_int,
    response: *mut *mut c_char,
    fmt: *const c_char,
    args: VaList<'_>,
) -> c_int {
    let errno = Errno::last();
    if !response.is_null() {
        // SAFETY: the caller has a pointer to a pointer, or NULL.
        unsafe { response.write(ptr::null_mut()) };
    }
    // SAFETY: up to the caller.
    let Some(handle) = (unsafe { Handle::from_ptr(pamh, "pam_get_item") }) else {
        return PAM_SYSTEM_ERR;
    };
    // SAFETY: up to the caller.
    let Some(text) = (unsafe { format(errno, fmt, args) }) else {
        handle.log(LOG_ERR, "vasprintf: out of memory");
        return PAM_BUF_ERR;
    };
    let (r, answer) = prompt(handle, style, &text);
    if !response.is_null()
        && let Some(answer) = answer
    {
        let answer = std::mem::ManuallyDrop::new(answer);
        // SAFETY: as above. The caller frees the string.
        unsafe { response.write(answer.0.resp) };
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_vprompt(
    pamh: *mut PamHandle,
    style: c_int,
    response: *mut *mut c_char,
    fmt: *const c_char,
    args: VaList<'_>,
) -> c_int {
    // SAFETY: up to the module.
    unsafe { vprompt(pamh, style, response, fmt, args) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_prompt(
    pamh: *mut PamHandle,
    style: c_int,
    response: *mut *mut c_char,
    fmt: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: up to the module.
    unsafe { vprompt(pamh, style, response, fmt, args) }
}

/// `pam_get_authtok_internal()`, without what only counts while a password is changed.
fn authtok(handle: &Handle, item: c_int, text: Option<&CStr>) -> Result<*const c_char, c_int> {
    let before = handle.item(item);
    if let Ok(p) = before
        && !p.is_null()
    {
        return Ok(p.cast());
    }
    if handle.option(b"use_first_pass").is_some() {
        return Err(PAM_AUTH_ERR);
    }
    let text = text.unwrap_or(if item == PAM_OLDAUTHTOK {
        c"Current password: "
    } else {
        c"Password: "
    });
    let (r, answer) = prompt(handle, PAM_PROMPT_ECHO_OFF, text);
    let answer = answer.filter(|a| r == PAM_SUCCESS && !a.0.resp.is_null());
    let answer = answer.ok_or(PAM_AUTHTOK_ERR)?;
    // SAFETY: the answer is a string. There are other items than strings, but none of them gets here, since they are not NULL or not known.
    match unsafe { handle.set_item(item, answer.0.resp.cast_const().cast()) } {
        PAM_SUCCESS => Ok(handle.item(item)?.cast()),
        e => Err(e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_get_authtok(
    pamh: *mut PamHandle,
    item: c_int,
    authtok: *mut *const c_char,
    prompt: *const c_char,
) -> c_int {
    // SAFETY: up to the module.
    unsafe {
        let Some(handle) = Handle::from_ptr(pamh, "pam_get_authtok_internal") else {
            return PAM_SYSTEM_ERR;
        };
        // The only two that are for this. With another one C asks, and then sets that item to the password.
        if authtok.is_null() || !matches!(item, PAM_AUTHTOK | PAM_OLDAUTHTOK) {
            return PAM_SYSTEM_ERR;
        }
        match self::authtok(handle, item, opt_str(prompt)) {
            Ok(p) => {
                authtok.write(p);
                PAM_SUCCESS
            }
            Err(e) => e,
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_get_authtok_noverify(
    pamh: *mut PamHandle,
    authtok: *mut *const c_char,
    prompt: *const c_char,
) -> c_int {
    // SAFETY: up to the module.
    unsafe { pam_get_authtok(pamh, PAM_AUTHTOK, authtok, prompt) }
}

/// Only does something while a password is changed, which never happens here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_get_authtok_verify(
    pamh: *mut PamHandle,
    _authtok: *mut *const c_char,
    _prompt: *const c_char,
) -> c_int {
    // SAFETY: up to the module.
    let _ = unsafe { Handle::from_ptr(pamh, "pam_get_authtok_verify") };
    PAM_SYSTEM_ERR
}

// What is for programs. Modules of upstream do not load if one of these is missing, although they never call them. A program of ours uses
// `Transaction` instead.

/// Runs a stack, but not for a module: it would be the one that calls it.
unsafe fn run(pamh: *mut PamHandle, function: &str, flags: c_int, choice: Choice) -> c_int {
    // SAFETY: up to the caller.
    match unsafe { Handle::from_ptr(pamh, function) } {
        Some(handle) if !handle.is_from_module() => dispatch(handle, flags, choice),
        _ => PAM_SYSTEM_ERR,
    }
}

macro_rules! stacks {
    ($($name:ident: $choice:ident),+ $(,)?) => { $(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(pamh: *mut PamHandle, flags: c_int) -> c_int {
            // SAFETY: up to the caller.
            unsafe { run(pamh, stringify!($name), flags, Choice::$choice) }
        }
    )+ };
}

stacks! {
    pam_acct_mgmt: Account,
    pam_open_session: OpenSession,
    pam_close_session: CloseSession,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_setcred(pamh: *mut PamHandle, flags: c_int) -> c_int {
    let flags = if flags == 0 {
        PAM_ESTABLISH_CRED
    } else {
        flags
    };
    // SAFETY: up to the caller.
    unsafe { run(pamh, "pam_setcred", flags, Choice::SetCred) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_start_confdir(
    service_name: *const c_char,
    user: *const c_char,
    pam_conversation: *const PamConv,
    confdir: *const c_char,
    pamh: *mut *mut PamHandle,
) -> c_int {
    let missing = [
        ("pamh", pamh.is_null()),
        ("service", service_name.is_null()),
        ("conv", pam_conversation.is_null()),
    ];
    if let Some((name, _)) = missing.iter().find(|(_, missing)| *missing) {
        log_without_handle(
            LOG_CRIT,
            &format!("pam_start: invalid argument: {name} == NULL"),
        );
        return PAM_SYSTEM_ERR;
    }
    // SAFETY: up to the caller.
    unsafe {
        let mut directories = Directories::default();
        if let Some(d) = opt_str(confdir) {
            directories.configuration = vec![OsStr::from_bytes(d.to_bytes()).into()];
            directories.file = None;
        }
        pamh.write(ptr::null_mut());
        let service = CStr::from_ptr(service_name);
        match Handle::new(service, opt_str(user), *pam_conversation, directories) {
            Ok(handle) => {
                pamh.write(Box::into_raw(handle).cast());
                PAM_SUCCESS
            }
            Err(e) => e,
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_start(
    service_name: *const c_char,
    user: *const c_char,
    pam_conversation: *const PamConv,
    pamh: *mut *mut PamHandle,
) -> c_int {
    // SAFETY: up to the caller.
    unsafe { pam_start_confdir(service_name, user, pam_conversation, ptr::null(), pamh) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_end(pamh: *mut PamHandle, pam_status: c_int) -> c_int {
    // SAFETY: up to the caller.
    match unsafe { Handle::from_ptr(pamh, "pam_end") } {
        Some(handle) if !handle.is_from_module() => {}
        _ => return PAM_SYSTEM_ERR,
    }
    // SAFETY: from `pam_start_confdir()`, and the caller must not use it any more.
    unsafe { Box::from_raw(pamh.cast::<Handle>()) }.end(pam_status);
    PAM_SUCCESS
}

/// Not there, see the comment of the crate, so nobody is who they say.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_authenticate(_pamh: *mut PamHandle, _flags: c_int) -> c_int {
    log_without_handle(LOG_ERR, "pam_authenticate: not supported");
    PAM_SYSTEM_ERR
}

/// Not there either.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_chauthtok(_pamh: *mut PamHandle, _flags: c_int) -> c_int {
    log_without_handle(LOG_ERR, "pam_chauthtok: not supported");
    PAM_SYSTEM_ERR
}
