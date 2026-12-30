//! For the program: what `pam_appl.h` has.

use std::ffi::{CStr, c_int};
use std::path::PathBuf;
use std::ptr::NonNull;

use sd_basic::config::{PAM_MODULE_DIR, PAM_MODULES_IN_RUST, PAM_SCONFIGDIR, PAM_VENDORDIR};
use sd_basic::log::LOG_ERR;
use sd_basic::pam_util::*;

use crate::dispatch::{Choice, dispatch};
use crate::handle::{Handle, log_without_handle, strerror};

/// Where the configuration and the modules are.
#[derive(Clone, Debug)]
pub struct Directories {
    /// The first one that has a file for the service counts.
    pub configuration: Vec<PathBuf>,
    /// One file for all services, for systems that have none of these directories.
    pub file: Option<PathBuf>,
    pub modules: PathBuf,
    /// For the files of the modules: `/etc/security`.
    pub settings: PathBuf,
    /// What the distribution has in place of /etc.
    pub vendor: Option<PathBuf>,
    /// Whether modules in Rust stand in for some of those in `modules`.
    pub linked_in: bool,
}

impl Default for Directories {
    fn default() -> Self {
        let vendor = (!PAM_VENDORDIR.is_empty()).then(|| PathBuf::from(PAM_VENDORDIR));
        let mut configuration = vec!["/etc/pam.d".into(), "/usr/lib/pam.d".into()];
        configuration.extend(vendor.as_ref().map(|v| v.join("pam.d")));
        Self {
            configuration,
            file: Some("/etc/pam.conf".into()),
            modules: PAM_MODULE_DIR.into(),
            settings: PAM_SCONFIGDIR.into(),
            vendor,
            linked_in: PAM_MODULES_IN_RUST,
        }
    }
}

type PamResult<T = ()> = Result<T, c_int>;

/// From `pam_start()` to `pam_end()`. Errors are codes of PAM. Nothing happens when it is dropped: after a fork there are two of them, and only one is
/// to be ended.
pub struct Transaction(NonNull<Handle>);

impl Transaction {
    /// Reads the configuration, and loads all modules that it names.
    ///
    /// # Safety
    ///
    /// The conversation function has to accept its data as long as modules can call it.
    pub unsafe fn start(service: &CStr, user: &CStr, conversation: PamConv) -> PamResult<Self> {
        // SAFETY: up to the caller.
        unsafe { Self::start_in(Directories::default(), service, user, conversation) }
    }

    /// The same with files from somewhere else.
    ///
    /// # Safety
    ///
    /// The conversation function has to accept its data as long as modules can call it.
    pub unsafe fn start_in(
        directories: Directories,
        service: &CStr,
        user: &CStr,
        conversation: PamConv,
    ) -> PamResult<Self> {
        // SAFETY: up to the caller.
        let handle = unsafe { Handle::new(service, Some(user), conversation, directories) }?;
        Ok(Self(NonNull::from(Box::leak(handle))))
    }

    #[cfg(test)]
    pub(crate) fn handle_ptr(&self) -> *mut PamHandle {
        self.handle().as_ptr()
    }

    fn handle(&self) -> &Handle {
        // SAFETY: valid until end(), which takes the transaction. Nobody has a mutable reference.
        unsafe { self.0.as_ref() }
    }

    /// Whether a stack names a module that only a program with a C library can load. A stack that cannot be read is left to that one as well.
    #[cfg(libc_in_rust)]
    pub fn needs_c_library(&self) -> bool {
        self.handle().services().map_or(true, |s| s.has_foreign())
    }

    /// Sets an item that is a string.
    pub fn set_item(&self, item: c_int, value: &CStr) -> PamResult {
        if matches!(item, PAM_CONV | PAM_FAIL_DELAY | PAM_XAUTHDATA) {
            return Err(PAM_BAD_ITEM);
        }
        // SAFETY: the others are strings.
        code(unsafe { self.handle().set_item(item, value.as_ptr().cast()) })
    }

    /// Sets `NAME=VALUE`, or unsets `NAME`.
    pub fn putenv(&self, assignment: &CStr) -> PamResult {
        code(self.handle().putenv(assignment))
    }

    /// The environment that the modules want.
    pub fn environment(&self) -> Vec<Vec<u8>> {
        self.handle().environment()
    }

    /// Whether the account may be used now.
    pub fn acct_mgmt(&self, flags: c_int) -> PamResult {
        code(dispatch(self.handle(), flags, Choice::Account))
    }

    pub fn setcred(&self, flags: c_int) -> PamResult {
        let flags = if flags == 0 {
            PAM_ESTABLISH_CRED
        } else {
            flags
        };
        code(dispatch(self.handle(), flags, Choice::SetCred))
    }

    pub fn open_session(&self, flags: c_int) -> PamResult {
        code(dispatch(self.handle(), flags, Choice::OpenSession))
    }

    pub fn close_session(&self, flags: c_int) -> PamResult {
        code(dispatch(self.handle(), flags, Choice::CloseSession))
    }

    /// `pam_syslog_pam_error()`
    pub fn log(&self, level: c_int, message: &str, error: c_int) {
        self.handle()
            .log(level, &format!("{message}: {}", strerror(error)));
    }

    /// `pam_end()`. The status tells the modules how it went.
    pub fn end(self, status: c_int) {
        // SAFETY: from a box, and this was the only one that knows it.
        unsafe { Box::from_raw(self.0.as_ptr()) }.end(status);
    }
}

/// `pam_syslog_pam_error()` where there is no transaction.
pub fn log_error(message: &str, error: c_int) {
    log_without_handle(LOG_ERR, &format!("{message}: {}", strerror(error)));
}

fn code(r: c_int) -> PamResult {
    if r == PAM_SUCCESS { Ok(()) } else { Err(r) }
}
