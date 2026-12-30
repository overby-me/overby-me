//! `src/shared/pam-util.c`: the interface of libpam, for modules. `sd-pam` is what stands in for the library itself.

use std::ffi::{CStr, CString};
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::panic::{AssertUnwindSafe, catch_unwind};

use libc::{c_char, c_int, c_void};

use crate::dlfcn_util::{copy_string, take_string};
use crate::dlsym_table;
use crate::errno::strerror;
use crate::log::{LOG_DEBUG, LOG_ERR, LogTarget, log_set_open_when_needed, log_set_target};
use crate::{Errno, Result};

pub const PAM_SUCCESS: c_int = 0;
pub const PAM_OPEN_ERR: c_int = 1;
pub const PAM_SYMBOL_ERR: c_int = 2;
pub const PAM_SERVICE_ERR: c_int = 3;
pub const PAM_SYSTEM_ERR: c_int = 4;
pub const PAM_BUF_ERR: c_int = 5;
pub const PAM_PERM_DENIED: c_int = 6;
pub const PAM_AUTH_ERR: c_int = 7;
pub const PAM_CRED_INSUFFICIENT: c_int = 8;
pub const PAM_AUTHINFO_UNAVAIL: c_int = 9;
pub const PAM_USER_UNKNOWN: c_int = 10;
pub const PAM_MAXTRIES: c_int = 11;
pub const PAM_NEW_AUTHTOK_REQD: c_int = 12;
pub const PAM_ACCT_EXPIRED: c_int = 13;
pub const PAM_SESSION_ERR: c_int = 14;
pub const PAM_CRED_UNAVAIL: c_int = 15;
pub const PAM_CRED_EXPIRED: c_int = 16;
pub const PAM_CRED_ERR: c_int = 17;
pub const PAM_NO_MODULE_DATA: c_int = 18;
pub const PAM_CONV_ERR: c_int = 19;
pub const PAM_AUTHTOK_ERR: c_int = 20;
pub const PAM_AUTHTOK_RECOVERY_ERR: c_int = 21;
pub const PAM_AUTHTOK_LOCK_BUSY: c_int = 22;
pub const PAM_AUTHTOK_DISABLE_AGING: c_int = 23;
pub const PAM_TRY_AGAIN: c_int = 24;
pub const PAM_IGNORE: c_int = 25;
pub const PAM_ABORT: c_int = 26;
pub const PAM_AUTHTOK_EXPIRED: c_int = 27;
pub const PAM_MODULE_UNKNOWN: c_int = 28;
pub const PAM_BAD_ITEM: c_int = 29;
pub const PAM_CONV_AGAIN: c_int = 30;
pub const PAM_INCOMPLETE: c_int = 31;

pub const PAM_SILENT: c_int = 0x8000;
pub const PAM_ESTABLISH_CRED: c_int = 0x2;
pub const PAM_DELETE_CRED: c_int = 0x4;
pub const PAM_REINITIALIZE_CRED: c_int = 0x8;
pub const PAM_REFRESH_CRED: c_int = 0x10;
pub const PAM_PRELIM_CHECK: c_int = 0x4000;
pub const PAM_DATA_REPLACE: c_int = 0x2000_0000;
pub const PAM_DATA_SILENT: c_int = 0x4000_0000;

pub const PAM_SERVICE: c_int = 1;
pub const PAM_USER: c_int = 2;
pub const PAM_TTY: c_int = 3;
pub const PAM_RHOST: c_int = 4;
pub const PAM_CONV: c_int = 5;
pub const PAM_AUTHTOK: c_int = 6;
pub const PAM_OLDAUTHTOK: c_int = 7;
pub const PAM_RUSER: c_int = 8;
pub const PAM_USER_PROMPT: c_int = 9;
pub const PAM_FAIL_DELAY: c_int = 10;
pub const PAM_XDISPLAY: c_int = 11;
pub const PAM_XAUTHDATA: c_int = 12;
pub const PAM_AUTHTOK_TYPE: c_int = 13;

pub const PAM_PROMPT_ECHO_OFF: c_int = 1;
pub const PAM_PROMPT_ECHO_ON: c_int = 2;
pub const PAM_ERROR_MSG: c_int = 3;
pub const PAM_TEXT_INFO: c_int = 4;

/// `pam_handle_t`
#[repr(C)]
pub struct PamHandle {
    _opaque: [u8; 0],
}

#[repr(C)]
pub struct PamMessage {
    pub msg_style: c_int,
    pub msg: *const c_char,
}

/// Allocated by the conversation function with malloc(), and freed by libpam or the module.
#[repr(C)]
pub struct PamResponse {
    pub resp: *mut c_char,
    pub resp_retcode: c_int,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct PamConv {
    /// Missing in a program that talks to nobody
    pub conv: Option<
        unsafe extern "C" fn(
            c_int,
            *const *const PamMessage,
            *mut *mut PamResponse,
            *mut c_void,
        ) -> c_int,
    >,
    pub appdata_ptr: *mut c_void,
}

/// What libpam calls when it drops the data of a module, or replaces it.
pub type PamCleanup = unsafe extern "C" fn(*mut PamHandle, *mut c_void, c_int);

dlsym_table! {
    /// Whoever has called a module has the library, so nothing is loaded.
    pub struct LibPam("libpam.so.0", loaded already) {
        pam_get_authtok_noverify: fn(*mut PamHandle, *mut *const c_char, *const c_char) -> c_int,
        pam_get_authtok_verify: fn(*mut PamHandle, *mut *const c_char, *const c_char) -> c_int,
        pam_get_data: fn(*const PamHandle, *const c_char, *mut *const c_void) -> c_int,
        pam_get_item: fn(*const PamHandle, c_int, *mut *const c_void) -> c_int,
        pam_get_user: fn(*mut PamHandle, *mut *const c_char, *const c_char) -> c_int,
        pam_getenv: fn(*mut PamHandle, *const c_char) -> *const c_char,
        pam_prompt: fn(*mut PamHandle, c_int, *mut *mut c_char, *const c_char; ...) -> c_int,
        pam_putenv: fn(*mut PamHandle, *const c_char) -> c_int,
        pam_set_data: fn(*mut PamHandle, *const c_char, *mut c_void, Option<PamCleanup>) -> c_int,
        pam_set_item: fn(*mut PamHandle, c_int, *const c_void) -> c_int,
        pam_strerror: fn(*mut PamHandle, c_int) -> *const c_char,
        pam_syslog: fn(*const PamHandle, c_int, *const c_char; ...),
    }
}

/// Logs the way PAM modules do, `@PAMERR@` at the end standing for the text of the error, which is
/// returned.
///
/// # Safety
///
/// The handle has to be valid, or NULL.
pub unsafe fn pam_syslog_pam_error(
    pam: &LibPam,
    pamh: *mut PamHandle,
    level: i32,
    error: c_int,
    message: &str,
) -> c_int {
    let message = match message.strip_suffix("@PAMERR@") {
        Some(m) => {
            // SAFETY: the function does not look at the handle.
            let text = unsafe { (pam.pam_strerror)(pamh, error) };
            // SAFETY: a static string, for unknown errors as well.
            let text = unsafe { copy_string(text) };
            format!("{m}{}", text.unwrap_or_default())
        }
        None => message.to_owned(),
    };
    if let Ok(message) = CString::new(message) {
        // SAFETY: the format takes one string, and the handle is the caller's.
        unsafe { (pam.pam_syslog)(pamh, level, c"%s".as_ptr(), message.as_ptr()) };
    }
    error
}

/// To be called first by each function of a module, which logs the way the others do.
pub fn pam_log_setup() {
    // Whoever loaded us must not be left with a descriptor for syslog.
    log_set_open_when_needed(true);
    log_set_target(LogTarget::Syslog);
}

/// A function of a module: how it was called, the flags, and the arguments from the configuration.
pub type PamHook = fn(PamModule, c_int, &[String]) -> PamResult;

/// Runs a function of a module. A panic must not get into libpam, and is an error like any other there.
///
/// # Safety
///
/// The arguments are those that libpam has called us with.
pub unsafe fn pam_hook(
    pamh: *mut PamHandle,
    flags: c_int,
    argc: c_int,
    argv: *const *const c_char,
    f: PamHook,
) -> c_int {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the handle is valid during the call.
        let Ok(pam) = (unsafe { PamModule::new(pamh) }) else {
            return PAM_SERVICE_ERR;
        };
        pam_log_setup();
        let args: &[*const c_char] = match usize::try_from(argc) {
            // SAFETY: libpam gives us an array of that many strings, which it keeps until we return.
            Ok(n @ 1..) => unsafe { std::slice::from_raw_parts(argv, n) },
            // There may be no array then.
            _ => &[],
        };
        let args: Vec<String> = args
            .iter()
            // SAFETY: see above, each of them is a string.
            .map(|arg| unsafe { CStr::from_ptr(*arg) })
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        f(pam, flags, &args).err().unwrap_or(PAM_SUCCESS)
    }))
    .unwrap_or(PAM_SERVICE_ERR)
}

/// In a library: the functions that libpam looks for, and those that do the work.
#[macro_export]
macro_rules! pam_module {
    ($($name:ident: $f:path),+ $(,)?) => { $(
        /// # Safety
        ///
        /// libpam calls this.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(
            pamh: *mut $crate::pam_util::PamHandle,
            flags: ::std::ffi::c_int,
            argc: ::std::ffi::c_int,
            argv: *const *const ::std::ffi::c_char,
        ) -> ::std::ffi::c_int {
            // SAFETY: up to libpam.
            unsafe { $crate::pam_util::pam_hook(pamh, flags, argc, argv, $f) }
        }
    )+ };
}

pub fn errno_to_pam_error(e: Errno) -> c_int {
    if e == Errno::ENOMEM {
        PAM_BUF_ERR
    } else {
        PAM_SERVICE_ERR
    }
}

/// `pam_cleanup_free()`
unsafe extern "C" fn cleanup_free(_: *mut PamHandle, data: *mut c_void, _: c_int) {
    // SAFETY: only installed for data from malloc().
    unsafe { libc::free(data) };
}

/// `pam_cleanup_close()`
unsafe extern "C" fn cleanup_close(_: *mut PamHandle, data: *mut c_void, status: c_int) {
    // Then this is the payload of the new session, where the descriptor is closed already.
    if status & PAM_DATA_SILENT != 0 {
        return;
    }
    if let Some(fd) = ptr_to_fd(data) {
        // SAFETY: only installed for a descriptor that was given up for this.
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
    }
}

unsafe extern "C" fn cleanup_close_always(_: *mut PamHandle, data: *mut c_void, _: c_int) {
    if let Some(fd) = ptr_to_fd(data) {
        // SAFETY: the descriptor was given up for this. Not an `OwnedFd`: the payload may have closed it before.
        unsafe { libc::close(fd) };
    }
}

/// A value of a module that libpam keeps for it.
pub trait PamData: 'static {
    /// Called when the value is replaced or the transaction ends. `forked` if that is in a process forked off
    /// from the one that has set the value.
    fn cleanup(self, pam: &PamModule, forked: bool);
}

struct PamValue<T> {
    pid: libc::pid_t,
    value: T,
}

unsafe extern "C" fn cleanup_value<T: PamData>(pamh: *mut PamHandle, data: *mut c_void, _: c_int) {
    if data.is_null() {
        return;
    }
    // SAFETY: only installed for such a box, which nobody uses after that.
    let v = unsafe { Box::from_raw(data.cast::<PamValue<T>>()) };
    // SAFETY: the handle is valid during the call.
    if let Ok(pam) = unsafe { PamModule::new(pamh) } {
        // SAFETY: always succeeds. No cache, since the application may fork as it likes.
        let forked = v.pid != unsafe { libc::getpid() };
        v.value.cleanup(&pam, forked);
    }
}

/// `POINTER_MAX`: in place of a string, for something that is known not to exist.
fn invalid_ptr() -> *mut c_void {
    std::ptr::without_provenance_mut(usize::MAX)
}

/// `FD_TO_PTR()`: one more, since NULL stands for no data.
fn fd_to_ptr(fd: RawFd) -> *mut c_void {
    std::ptr::without_provenance_mut(fd as usize + 1)
}

fn ptr_to_fd(p: *const c_void) -> Option<RawFd> {
    RawFd::try_from(p.addr())
        .ok()
        .filter(|fd| *fd > 0)
        .map(|fd| fd - 1)
}

/// The side of a module. Errors are codes of PAM. Text that is not UTF-8 gets replacement characters.
#[derive(Clone, Copy)]
pub struct PamModule {
    lib: &'static LibPam,
    handle: *mut PamHandle,
}

type PamResult<T = ()> = std::result::Result<T, c_int>;

fn pam_result(r: c_int) -> PamResult {
    if r == PAM_SUCCESS { Ok(()) } else { Err(r) }
}

fn cstring(s: &str) -> PamResult<CString> {
    CString::new(s).map_err(|_e| PAM_BUF_ERR)
}

impl PamModule {
    /// # Safety
    ///
    /// The handle has to be the one the module was called with, and must not be used after that.
    pub unsafe fn new(handle: *mut PamHandle) -> Result<Self> {
        Ok(Self {
            lib: LibPam::get(LOG_DEBUG)?,
            handle,
        })
    }

    /// For a module that is linked in: these functions instead of those of the libpam that is loaded.
    ///
    /// # Safety
    ///
    /// The handle has to be one of theirs, and must not be used after the module returns.
    pub unsafe fn with_library(lib: &'static LibPam, handle: *mut PamHandle) -> Self {
        Self { lib, handle }
    }

    pub fn syslog(&self, level: i32, message: &str) {
        self.syslog_pam_error(level, PAM_SUCCESS, message);
    }

    /// `pam_syslog_pam_error()`: `@PAMERR@` at the end stands for the text of the error.
    pub fn syslog_pam_error(&self, level: i32, error: c_int, message: &str) -> c_int {
        // SAFETY: the handle is valid as long as this exists.
        unsafe { pam_syslog_pam_error(self.lib, self.handle, level, error, message) }
    }

    /// `pam_syslog_errno()`: `%m` at the end stands for the text of the error. Returns what a module makes of it.
    pub fn syslog_errno(&self, level: i32, e: Errno, message: &str) -> c_int {
        match message.strip_suffix("%m") {
            Some(m) => self.syslog(level, &format!("{m}{}", strerror(e))),
            None => self.syslog(level, message),
        }
        errno_to_pam_error(e)
    }

    /// Shows a message to who is logging in.
    pub fn info(&self, message: &str) {
        if let Ok(message) = CString::new(message) {
            let response = std::ptr::null_mut();
            // SAFETY: the format takes one string, and no response is wanted.
            unsafe {
                (self.lib.pam_prompt)(
                    self.handle,
                    PAM_TEXT_INFO,
                    response,
                    c"%s".as_ptr(),
                    message.as_ptr(),
                )
            };
        }
    }

    /// `pam_prompt_graceful()`: shows a message or asks a question. Unlike with pam_prompt() it is up to the caller to
    /// log that this is not possible.
    pub fn prompt_graceful(&self, style: c_int, message: &str) -> PamResult<Option<String>> {
        let message = cstring(message)?;
        let mut conv: *const PamConv = std::ptr::null();
        // SAFETY: the item is a pointer to this structure, which belongs to the handle.
        let r = unsafe { (self.lib.pam_get_item)(self.handle, PAM_CONV, (&raw mut conv).cast()) };
        if !matches!(r, PAM_SUCCESS | PAM_BAD_ITEM) {
            let message = "Failed to get conversation function structure: @PAMERR@";
            return Err(self.syslog_pam_error(LOG_DEBUG, r, message));
        }
        // SAFETY: NULL or valid.
        let conv = unsafe { conv.as_ref() };
        let Some((conv, function)) = conv.and_then(|c| Some((c, c.conv?))) else {
            self.syslog(LOG_DEBUG, "No conversation function.");
            return Err(PAM_SYSTEM_ERR);
        };

        let message = PamMessage {
            msg_style: style,
            msg: message.as_ptr(),
        };
        let messages = &raw const message;
        let mut response: *mut PamResponse = std::ptr::null_mut();
        // SAFETY: one message, and room for the pointer to one response. The data belongs to the function.
        let r = unsafe { function(1, &raw const messages, &raw mut response, conv.appdata_ptr) };
        // SAFETY: still NULL, or a response from malloc().
        let text = unsafe { response.as_ref() }.map(|response| response.resp);
        // SAFETY: the response is ours to free. NULL is fine.
        unsafe { libc::free(response.cast()) };
        // SAFETY: so is the string in it, which may be missing.
        let text = text.and_then(|text| unsafe { take_string(text) });
        if r != PAM_SUCCESS {
            let message = "Conversation function failed: @PAMERR@";
            return Err(self.syslog_pam_error(LOG_DEBUG, r, message));
        }
        Ok(text)
    }

    /// Asks for a new password with `pam_get_authtok_noverify()`, or with `pam_get_authtok_verify()` for the password
    /// `repeat` once more. PAM puts "Retype" in front of the prompt then.
    pub fn authtok(&self, repeat: Option<&str>, prompt: &str) -> PamResult<Option<String>> {
        let prompt = cstring(prompt)?;
        let repeat = repeat.map(cstring).transpose()?;
        // What was entered is compared with the string this points to.
        let mut p = repeat.as_ref().map_or(std::ptr::null(), |r| r.as_ptr());
        let get = if repeat.is_some() {
            self.lib.pam_get_authtok_verify
        } else {
            self.lib.pam_get_authtok_noverify
        };
        // SAFETY: takes a string or NULL, and puts another one in its place.
        pam_result(unsafe { get(self.handle, &raw mut p, prompt.as_ptr()) })?;
        // SAFETY: NULL, or a string that belongs to the handle.
        Ok(unsafe { copy_string(p) })
    }

    pub fn user(&self) -> PamResult<Option<String>> {
        let mut p = std::ptr::null();
        // SAFETY: only stores a pointer, and has a prompt of its own.
        let r = unsafe { (self.lib.pam_get_user)(self.handle, &raw mut p, std::ptr::null()) };
        pam_result(r)?;
        // SAFETY: NULL, or a string that belongs to the handle.
        Ok(unsafe { copy_string(p) })
    }

    /// One of the items that are strings. `None` also if libpam does not know it.
    pub fn item(&self, item: c_int) -> PamResult<Option<String>> {
        let mut p = std::ptr::null();
        // SAFETY: only stores a pointer.
        match unsafe { (self.lib.pam_get_item)(self.handle, item, &raw mut p) } {
            // SAFETY: NULL, or a string that belongs to the handle.
            PAM_SUCCESS => Ok(unsafe { copy_string(p.cast()) }),
            PAM_BAD_ITEM => Ok(None),
            r => Err(r),
        }
    }

    pub fn set_item(&self, item: c_int, value: &CStr) -> PamResult {
        // SAFETY: libpam copies the string.
        pam_result(unsafe { (self.lib.pam_set_item)(self.handle, item, value.as_ptr().cast()) })
    }

    pub fn getenv(&self, key: &str) -> Option<String> {
        let key = CString::new(key).ok()?;
        // SAFETY: the key outlives the call.
        let p = unsafe { (self.lib.pam_getenv)(self.handle, key.as_ptr()) };
        // SAFETY: NULL, or a string that belongs to the handle.
        unsafe { copy_string(p) }
    }

    /// Sets KEY=VALUE, or unsets KEY, which logs an error unless it is set.
    pub fn putenv(&self, assignment: &str) -> PamResult {
        let assignment = cstring(assignment)?;
        // SAFETY: libpam copies the string.
        pam_result(unsafe { (self.lib.pam_putenv)(self.handle, assignment.as_ptr()) })
    }

    /// The pointer is valid until the data is replaced. NULL if there is none.
    fn data(&self, name: &str) -> PamResult<*const c_void> {
        let name = cstring(name)?;
        let mut p = std::ptr::null();
        // SAFETY: only stores a pointer.
        match unsafe { (self.lib.pam_get_data)(self.handle, name.as_ptr(), &raw mut p) } {
            PAM_SUCCESS => Ok(p),
            PAM_NO_MODULE_DATA => Ok(std::ptr::null()),
            r => Err(r),
        }
    }

    /// # Safety
    ///
    /// The function has to be the right one for the data.
    unsafe fn set_data(
        &self,
        name: &str,
        data: *mut c_void,
        cleanup: Option<PamCleanup>,
    ) -> PamResult {
        let name = cstring(name)?;
        // SAFETY: up to the caller.
        pam_result(unsafe { (self.lib.pam_set_data)(self.handle, name.as_ptr(), data, cleanup) })
    }

    /// Data that some module set, and that is known to be a string.
    ///
    /// # Safety
    ///
    /// It has to be one.
    pub unsafe fn data_string(&self, name: &str) -> PamResult<Option<String>> {
        // SAFETY: up to the caller.
        self.data(name).map(|p| unsafe { copy_string(p.cast()) })
    }

    /// The same, `None` if nothing is known yet, and `Some(None)` after [`set_data_invalid`](Self::set_data_invalid).
    ///
    /// # Safety
    ///
    /// It has to be a string otherwise.
    pub unsafe fn data_string_or_invalid(&self, name: &str) -> PamResult<Option<Option<String>>> {
        let p = self.data(name)?;
        if p == invalid_ptr().cast_const() {
            return Ok(Some(None));
        }
        // SAFETY: up to the caller.
        Ok(unsafe { copy_string(p.cast()) }.map(Some))
    }

    pub fn set_data_invalid(&self, name: &str) -> PamResult {
        // SAFETY: this is no pointer to anything, and there is nothing to clean up.
        unsafe { self.set_data(name, invalid_ptr(), None) }
    }

    pub fn set_data_string(&self, name: &str, value: &str) -> PamResult {
        let value = cstring(value)?;
        self.set_data_bytes(name, value.as_bytes_with_nul())
    }

    /// A copy of what is to be read with [`data_bytes`](Self::data_bytes) again.
    pub fn set_data_bytes(&self, name: &str, value: &[u8]) -> PamResult {
        // SAFETY: the size is not 0, and NULL is checked for.
        let p = unsafe { libc::malloc(value.len().max(1)) };
        if p.is_null() {
            return Err(PAM_BUF_ERR);
        }
        // SAFETY: the new memory is as large as the value.
        unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), p.cast(), value.len()) };
        // SAFETY: the function frees what comes from malloc().
        let r = unsafe { self.set_data(name, p, Some(cleanup_free)) };
        // SAFETY: still ours, since libpam did not take it.
        r.inspect_err(|_| unsafe { libc::free(p) })
    }

    /// # Safety
    ///
    /// The data has to have been set with at least that size.
    pub unsafe fn data_bytes<const N: usize>(&self, name: &str) -> PamResult<Option<[u8; N]>> {
        // SAFETY: up to the caller.
        self.data(name)
            .map(|p| (!p.is_null()).then(|| unsafe { p.cast::<[u8; N]>().read_unaligned() }))
    }

    /// Leaves a value to libpam. The library that does this must not be unloaded.
    pub fn set_data_value<T: PamData>(&self, name: &str, value: T) -> PamResult {
        // SAFETY: always succeeds.
        let pid = unsafe { libc::getpid() };
        let p = Box::into_raw(Box::new(PamValue { pid, value }));
        // SAFETY: the function takes such a box.
        let r = unsafe { self.set_data(name, p.cast(), Some(cleanup_value::<T>)) };
        // SAFETY: still ours, since libpam did not take it.
        r.inspect_err(|_| drop(unsafe { Box::from_raw(p) }))
    }

    /// # Safety
    ///
    /// The data has to have been set with this type.
    pub unsafe fn data_value<T: PamData + Clone>(&self, name: &str) -> PamResult<Option<T>> {
        let p = self.data(name)?.cast::<PamValue<T>>();
        // SAFETY: NULL or up to the caller.
        Ok(unsafe { p.as_ref() }.map(|v| v.value.clone()))
    }

    /// # Safety
    ///
    /// The function has to take the data for a descriptor that it may close.
    unsafe fn leave_fd(&self, name: &str, fd: OwnedFd, cleanup: Option<PamCleanup>) -> PamResult {
        let fd = fd.into_raw_fd();
        // SAFETY: up to the caller.
        let r = unsafe { self.set_data(name, fd_to_ptr(fd), cleanup) };
        // SAFETY: still ours, since libpam did not take it.
        r.inspect_err(|_| drop(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// Leaves a descriptor to libpam, which closes it with the session.
    pub fn set_data_fd(&self, name: &str, fd: OwnedFd) -> PamResult {
        // SAFETY: the function is made for this.
        unsafe { self.leave_fd(name, fd, Some(cleanup_close)) }
    }

    /// Like [`set_data_fd`](Self::set_data_fd), but the descriptor is closed in the forked off payload of the session
    /// as well, for one that must not stay open anywhere.
    pub fn set_data_fd_close_always(&self, name: &str, fd: OwnedFd) -> PamResult {
        // SAFETY: the function is made for this.
        unsafe { self.leave_fd(name, fd, Some(cleanup_close_always)) }
    }

    /// Like [`set_data_fd`](Self::set_data_fd), but the descriptor stays open until the process ends.
    pub fn set_data_fd_forever(&self, name: &str, fd: OwnedFd) -> PamResult {
        // SAFETY: there is no function.
        unsafe { self.leave_fd(name, fd, None) }
    }

    /// The number of a descriptor, which belongs to the handle.
    pub fn data_fd(&self, name: &str) -> PamResult<Option<RawFd>> {
        self.data(name).map(ptr_to_fd)
    }

    pub fn unset_data(&self, name: &str) -> PamResult {
        // SAFETY: there is nothing to clean up.
        unsafe { self.set_data(name, std::ptr::null_mut(), None) }
    }

    pub fn log_oom(&self) -> c_int {
        self.syslog_errno(LOG_ERR, Errno::ENOMEM, "Out of memory.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_are_not_null() {
        for fd in [0, 1, 1000] {
            assert!(!fd_to_ptr(fd).is_null());
            assert_eq!(ptr_to_fd(fd_to_ptr(fd)), Some(fd));
        }
        assert_eq!(ptr_to_fd(std::ptr::null()), None);
    }

    #[test]
    fn errors() {
        assert_eq!(errno_to_pam_error(Errno::ENOMEM), PAM_BUF_ERR);
        assert_eq!(errno_to_pam_error(Errno::ENOENT), PAM_SERVICE_ERR);
    }
}
