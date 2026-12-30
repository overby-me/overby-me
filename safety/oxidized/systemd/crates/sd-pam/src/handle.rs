//! `pam_handle_t`, from `pam_private.h`, `pam_start.c`, `pam_item.c`, `pam_env.c` and `pam_data.c`.

use std::cell::{Cell, RefCell, UnsafeCell};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::rc::Rc;

use sd_basic::Errno;
use sd_basic::log::{LOG_CRIT, LOG_ERR, LOG_WARNING};
use sd_basic::memory_util::Erased;
use sd_basic::pam_util::*;

use crate::config::{self, Entry, Services};
use crate::dispatch::{Choice, Former};
use crate::transaction::Directories;

/// `pam_strerror()`
pub(crate) fn strerror_c(code: c_int) -> &'static CStr {
    match code {
        PAM_SUCCESS => c"Success",
        PAM_ABORT => c"Critical error - immediate abort",
        PAM_OPEN_ERR => c"Failed to load module",
        PAM_SYMBOL_ERR => c"Symbol not found",
        PAM_SERVICE_ERR => c"Error in service module",
        PAM_SYSTEM_ERR => c"System error",
        PAM_BUF_ERR => c"Memory buffer error",
        PAM_PERM_DENIED => c"Permission denied",
        PAM_AUTH_ERR => c"Authentication failure",
        PAM_CRED_INSUFFICIENT => c"Insufficient credentials to access authentication data",
        PAM_AUTHINFO_UNAVAIL => c"Authentication service cannot retrieve authentication info",
        PAM_USER_UNKNOWN => c"User not known to the underlying authentication module",
        PAM_MAXTRIES => c"Have exhausted maximum number of retries for service",
        PAM_NEW_AUTHTOK_REQD => c"Authentication token is no longer valid; new one required",
        PAM_ACCT_EXPIRED => c"User account has expired",
        PAM_SESSION_ERR => c"Cannot make/remove an entry for the specified session",
        PAM_CRED_UNAVAIL => c"Authentication service cannot retrieve user credentials",
        PAM_CRED_EXPIRED => c"User credentials expired",
        PAM_CRED_ERR => c"Failure setting user credentials",
        PAM_NO_MODULE_DATA => c"No module specific data is present",
        PAM_BAD_ITEM => c"Bad item passed to pam_*_item()",
        PAM_CONV_ERR => c"Conversation error",
        PAM_AUTHTOK_ERR => c"Authentication token manipulation error",
        PAM_AUTHTOK_RECOVERY_ERR => c"Authentication information cannot be recovered",
        PAM_AUTHTOK_LOCK_BUSY => c"Authentication token lock busy",
        PAM_AUTHTOK_DISABLE_AGING => c"Authentication token aging disabled",
        PAM_TRY_AGAIN => c"Failed preliminary check by password service",
        PAM_IGNORE => c"The return value should be ignored by PAM dispatch",
        PAM_MODULE_UNKNOWN => c"Module is unknown",
        PAM_AUTHTOK_EXPIRED => c"Authentication token expired",
        PAM_CONV_AGAIN => c"Conversation is waiting for event",
        PAM_INCOMPLETE => c"Application needs to call libpam again",
        _ => c"Unknown PAM error",
    }
}

pub(crate) fn strerror(code: c_int) -> String {
    strerror_c(code).to_string_lossy().into_owned()
}

#[cfg(test)]
thread_local! {
    /// Tests do not write to the log of the system.
    pub(crate) static LOGGED: RefCell<Vec<(c_int, String)>> = const { RefCell::new(Vec::new()) };
}

/// Before there is a handle, and for what libpam logs without one.
pub(crate) fn log_without_handle(level: c_int, message: &str) {
    syslog(libc::LOG_AUTHPRIV | level, "PAM", message.as_bytes());
}

/// For what a program of its own does in C.
pub(crate) fn log_as_program(level: c_int, message: &str) {
    syslog(libc::LOG_AUTHPRIV | level, "", message.as_bytes());
}

fn syslog(priority: c_int, prefix: &str, message: &[u8]) {
    let mut text = prefix.as_bytes().to_vec();
    if !prefix.is_empty() {
        text.push(b' ');
    }
    text.extend_from_slice(message);
    text.retain(|c| *c != 0);
    #[cfg(test)]
    LOGGED.with_borrow_mut(|l| l.push((priority, String::from_utf8_lossy(&text).into_owned())));
    #[cfg(not(test))]
    if let Ok(text) = CString::new(text) {
        // SAFETY: the format takes one string.
        unsafe { libc::syslog(priority, c"%s".as_ptr(), text.as_ptr()) };
    }
}

/// A string for C, which may be a password. Its address stays the same as long as it exists.
pub(crate) struct Secret(Erased);

impl Secret {
    /// # Safety
    ///
    /// The pointer has to be NULL or a string.
    unsafe fn copy(p: *const c_char) -> Option<Self> {
        if p.is_null() {
            return None;
        }
        // SAFETY: up to the caller.
        Some(Self::from(unsafe { CStr::from_ptr(p) }))
    }

    pub(crate) fn as_ptr(&self) -> *const c_char {
        self.0.as_ptr().cast()
    }

    fn bytes(&self) -> &[u8] {
        self.0.strip_suffix(b"\0").unwrap_or(&self.0)
    }
}

impl From<&CStr> for Secret {
    fn from(s: &CStr) -> Self {
        Self(s.to_bytes_with_nul().to_vec().into())
    }
}

/// An item that is a string.
#[derive(Default)]
struct Item(RefCell<Option<Secret>>);

impl Item {
    fn as_ptr(&self) -> *const c_char {
        self.0.borrow().as_ref().map_or(ptr::null(), Secret::as_ptr)
    }

    /// # Safety
    ///
    /// The pointer has to be NULL or a string. It may be the one that is replaced.
    unsafe fn set(&self, p: *const c_char) {
        if p != self.as_ptr() {
            // SAFETY: up to the caller.
            let new = unsafe { Secret::copy(p) };
            self.0.replace(new);
        }
    }

    fn text(&self) -> Option<String> {
        let s = self.0.borrow();
        Some(String::from_utf8_lossy(s.as_ref()?.bytes()).into_owned())
    }
}

/// `struct pam_xauth_data`
#[repr(C)]
#[derive(Clone, Copy)]
struct XAuthData {
    namelen: c_int,
    name: *const c_char,
    datalen: c_int,
    data: *const c_char,
}

impl XAuthData {
    const NONE: Self = Self {
        namelen: 0,
        name: ptr::null(),
        datalen: 0,
        data: ptr::null(),
    };
}

/// `struct pam_data`
struct Data {
    name: CString,
    data: *mut c_void,
    cleanup: Option<PamCleanup>,
}

/// The entry whose module is running.
pub(crate) struct Current {
    pub entry: Rc<Entry>,
    pub choice: Choice,
}

/// What `pam_handle_t *` points to. A module calls back while the dispatcher runs, so everything is in cells, and nothing is borrowed while
/// a module, a conversation function or a cleanup function runs.
pub(crate) struct Handle {
    pub(crate) directories: Directories,
    service: Item,
    user: Item,
    user_prompt: Item,
    tty: Item,
    remote_user: Item,
    remote_host: Item,
    authtok: Item,
    old_authtok: Item,
    authtok_type: Item,
    x_display: Item,
    x_auth: UnsafeCell<XAuthData>,
    x_auth_buffers: RefCell<(Option<Secret>, Erased)>,
    fail_delay_function: Cell<*const c_void>,
    conversation: UnsafeCell<PamConv>,
    environment: RefCell<Vec<Secret>>,
    data: RefCell<Vec<Data>>,
    services: RefCell<Option<Rc<Services>>>,
    /// Those of a service that a module has replaced. Their modules may have left functions in `data`.
    retired: RefCell<Vec<Rc<Services>>>,
    former: RefCell<Option<Former>>,
    /// Whether a module is running, which can do some things that the program cannot.
    from_module: Cell<bool>,
    current: RefCell<Option<Current>>,
    audited: Cell<bool>,
    audit_error: Cell<Option<Errno>>,
    pub(crate) questions: Questions,
}

/// What became of asking for the name of the user.
#[derive(Default)]
pub(crate) struct Questions {
    failed: Cell<c_int>,
    waiting: RefCell<Option<Secret>>,
}

impl Handle {
    /// `_pam_start_internal()`
    ///
    /// # Safety
    ///
    /// The conversation function has to accept its data as long as modules can call it.
    pub(crate) unsafe fn new(
        service: &CStr,
        user: Option<&CStr>,
        conversation: PamConv,
        directories: Directories,
    ) -> Result<Box<Self>, c_int> {
        let handle = Box::new(Self {
            directories,
            service: Item::default(),
            user: Item::default(),
            user_prompt: Item::default(),
            tty: Item::default(),
            remote_user: Item::default(),
            remote_host: Item::default(),
            authtok: Item::default(),
            old_authtok: Item::default(),
            authtok_type: Item::default(),
            x_display: Item::default(),
            x_auth: UnsafeCell::new(XAuthData::NONE),
            x_auth_buffers: RefCell::new((None, Vec::new().into())),
            fail_delay_function: Cell::new(ptr::null()),
            conversation: UnsafeCell::new(conversation),
            environment: RefCell::default(),
            data: RefCell::default(),
            services: RefCell::default(),
            retired: RefCell::default(),
            former: RefCell::default(),
            from_module: Cell::new(false),
            current: RefCell::default(),
            audited: Cell::new(false),
            audit_error: Cell::new(None),
            questions: Questions::default(),
        });
        // Only files right below /etc/pam.d.
        let bytes = service.to_bytes_with_nul();
        let slash = bytes.iter().rposition(|c| *c == b'/');
        let name = CStr::from_bytes_with_nul(&bytes[slash.map_or(0, |i| i + 1)..]);
        handle.set_service(name.map_err(|_e| PAM_SYSTEM_ERR)?);
        handle.user.0.replace(user.map(Secret::from));
        if let Err(e) = handle.services() {
            handle.log(LOG_ERR, "pam_start: failed to initialize handlers");
            return Err(e);
        }
        Ok(handle)
    }

    pub(crate) fn as_ptr(&self) -> *mut PamHandle {
        ptr::from_ref(self).cast_mut().cast()
    }

    /// # Safety
    ///
    /// The pointer has to be one of [`as_ptr`](Self::as_ptr) that is still valid, or NULL.
    pub(crate) unsafe fn from_ptr<'a>(pamh: *const PamHandle, function: &str) -> Option<&'a Self> {
        // SAFETY: up to the caller.
        let handle = unsafe { pamh.cast::<Self>().as_ref() };
        if handle.is_none() {
            let message = format!("{function}: NULL pam handle passed");
            syslog(libc::LOG_USER | LOG_ERR, "PAM", message.as_bytes());
        }
        handle
    }

    pub(crate) fn log(&self, level: c_int, message: &str) {
        self.log_bytes(level, message.as_bytes());
    }

    /// `pam_vsyslog()`
    pub(crate) fn log_bytes(&self, level: c_int, message: &[u8]) {
        let prefix = self.current.borrow().as_ref().map_or_else(
            || "PAM".to_owned(),
            |c| {
                format!(
                    "{}({}:{}):",
                    c.entry.name.to_string_lossy(),
                    self.service.text().unwrap_or_default(),
                    c.choice.name()
                )
            },
        );
        syslog(libc::LOG_AUTHPRIV | level, &prefix, message);
    }

    fn set_service(&self, name: &CStr) {
        let mut name = name.to_bytes_with_nul().to_vec();
        name.make_ascii_lowercase();
        self.service.0.replace(Some(Secret(name.into())));
    }

    pub(crate) fn service_name(&self) -> Vec<u8> {
        let s = self.service.0.borrow();
        s.as_ref().map_or_else(Vec::new, |s| s.bytes().to_vec())
    }

    pub(crate) fn is_service(&self, name: &[u8]) -> bool {
        self.service_name().eq_ignore_ascii_case(name)
    }

    /// Reads the configuration at the first call, and after `PAM_SERVICE` has changed.
    pub(crate) fn services(&self) -> Result<Rc<Services>, c_int> {
        if let Some(s) = self.services.borrow().as_ref() {
            return Ok(Rc::clone(s));
        }
        let services = Rc::new(config::read(self)?);
        self.services.replace(Some(Rc::clone(&services)));
        Ok(services)
    }

    pub(crate) fn set_current(&self, current: Option<Current>) {
        self.current.replace(current);
    }

    pub(crate) fn set_from_module(&self, yes: bool) {
        self.from_module.set(yes);
    }

    pub(crate) fn is_from_module(&self) -> bool {
        self.from_module.get()
    }

    pub(crate) fn stop(&self, former: Former) {
        self.former.replace(Some(former));
    }

    pub(crate) fn resume(&self) -> Option<Former> {
        self.former.take()
    }

    pub(crate) fn set_former(&self, former: Option<Former>) {
        self.former.replace(former);
    }

    pub(crate) fn is_audited(&self) -> bool {
        self.audited.get()
    }

    pub(crate) fn set_audited(&self) {
        self.audited.set(true);
    }

    /// Not the same error again and again.
    pub(crate) fn log_audit_error(&self, e: Errno) {
        if self.audit_error.replace(Some(e)) != Some(e) {
            let message = format!("audit_log_acct_message() failed: {}", e.desc());
            self.log(LOG_CRIT, &message);
        }
    }

    /// Passwords are for modules only.
    fn string_item(&self, item: c_int) -> Option<&Item> {
        Some(match item {
            PAM_SERVICE => &self.service,
            PAM_USER => &self.user,
            PAM_USER_PROMPT => &self.user_prompt,
            PAM_TTY => &self.tty,
            PAM_RUSER => &self.remote_user,
            PAM_RHOST => &self.remote_host,
            PAM_XDISPLAY => &self.x_display,
            PAM_AUTHTOK_TYPE => &self.authtok_type,
            PAM_AUTHTOK if self.from_module.get() => &self.authtok,
            PAM_OLDAUTHTOK if self.from_module.get() => &self.old_authtok,
            _ => return None,
        })
    }

    pub(crate) fn item_text(&self, item: c_int) -> Option<String> {
        self.string_item(item)?.text()
    }

    /// `pam_get_item()`. The pointer is valid until the item is set again.
    pub(crate) fn item(&self, item: c_int) -> Result<*const c_void, c_int> {
        Ok(match item {
            PAM_CONV => self.conversation.get().cast_const().cast(),
            PAM_FAIL_DELAY => self.fail_delay_function.get(),
            PAM_XAUTHDATA => self.x_auth.get().cast_const().cast(),
            _ => self.string_item(item).ok_or(PAM_BAD_ITEM)?.as_ptr().cast(),
        })
    }

    /// `pam_set_item()`
    ///
    /// # Safety
    ///
    /// The pointer has to be NULL or what belongs to the item.
    pub(crate) unsafe fn set_item(&self, item: c_int, p: *const c_void) -> c_int {
        match item {
            PAM_SERVICE => {
                if p.is_null() {
                    self.log(LOG_ERR, "pam_set_item: attempt to set service to NULL");
                    return PAM_BAD_ITEM;
                }
                // SAFETY: a string, which may be the old one, so there is a copy first.
                let name = unsafe { CStr::from_ptr(p.cast()) }.to_owned();
                self.retired.borrow_mut().extend(self.services.take());
                self.set_service(&name);
            }
            PAM_CONV => {
                // SAFETY: NULL or such a structure.
                let Some(conv) = (unsafe { p.cast::<PamConv>().as_ref() }) else {
                    self.log(LOG_ERR, "pam_set_item: attempt to set conv() to NULL");
                    return PAM_PERM_DENIED;
                };
                let conv = *conv;
                // SAFETY: nobody has a reference to it, only pointers.
                unsafe { self.conversation.get().write(conv) };
                self.questions.failed.set(PAM_SUCCESS);
            }
            PAM_FAIL_DELAY => self.fail_delay_function.set(p),
            // SAFETY: as for the caller.
            PAM_XAUTHDATA => return unsafe { self.set_x_auth(p.cast()) },
            _ => {
                let Some(i) = self.string_item(item) else {
                    return PAM_BAD_ITEM;
                };
                // SAFETY: NULL or a string.
                unsafe { i.set(p.cast()) };
                if matches!(item, PAM_USER | PAM_USER_PROMPT) {
                    self.questions.failed.set(PAM_SUCCESS);
                }
            }
        }
        PAM_SUCCESS
    }

    /// # Safety
    ///
    /// The pointer has to be NULL or such a structure.
    unsafe fn set_x_auth(&self, p: *const XAuthData) -> c_int {
        if p == self.x_auth.get().cast_const() {
            return PAM_SUCCESS;
        }
        // SAFETY: up to the caller.
        let Some(new) = (unsafe { p.as_ref() }).copied() else {
            return PAM_BAD_ITEM;
        };
        // SAFETY: NULL or a string.
        let name = unsafe { Secret::copy(new.name) };
        let data = match usize::try_from(new.datalen) {
            Ok(n) if !new.data.is_null() => {
                // SAFETY: the structure says that there are so many.
                Some(unsafe { std::slice::from_raw_parts(new.data.cast::<u8>(), n) }.to_vec())
            }
            _ => None,
        };
        let (value, buffers, r) = match (name, data) {
            (Some(name), Some(data)) => {
                let data = Erased::from(data);
                let value = XAuthData {
                    namelen: new.namelen,
                    name: name.as_ptr(),
                    datalen: new.datalen,
                    data: data.as_ptr().cast(),
                };
                (value, (Some(name), data), PAM_SUCCESS)
            }
            _ => (XAuthData::NONE, (None, Vec::new().into()), PAM_BUF_ERR),
        };
        // SAFETY: nobody has a reference to it, only pointers.
        unsafe { self.x_auth.get().write(value) };
        self.x_auth_buffers.replace(buffers);
        r
    }

    /// `_pam_search_env()`
    fn find_variable(&self, name: &[u8]) -> Option<usize> {
        self.environment.borrow().iter().position(|v| {
            v.bytes()
                .strip_prefix(name)
                .is_some_and(|r| r.starts_with(b"="))
        })
    }

    /// `pam_putenv()`: sets `NAME=VALUE`, or unsets `NAME`.
    pub(crate) fn putenv(&self, assignment: &CStr) -> c_int {
        let bytes = assignment.to_bytes();
        let name = bytes.split(|c| *c == b'=').next().unwrap_or_default();
        if name.is_empty() {
            self.log(LOG_ERR, "pam_putenv: bad variable");
            return PAM_BAD_ITEM;
        }
        let at = self.find_variable(name);
        let sets = name.len() < bytes.len();
        // The argument may be a string of the environment, so the old one goes last.
        let new = Secret::from(assignment);
        let mut environment = self.environment.borrow_mut();
        match (at, sets) {
            (Some(i), true) => environment[i] = new,
            (None, true) => environment.push(new),
            (Some(i), false) => drop(environment.remove(i)),
            (None, false) => {
                drop(environment);
                let name = String::from_utf8_lossy(bytes);
                let message = format!("pam_putenv: delete non-existent entry; {name}");
                self.log(LOG_ERR, &message);
                return PAM_BAD_ITEM;
            }
        }
        PAM_SUCCESS
    }

    /// `pam_getenv()`. The pointer is valid until the variable is set again.
    pub(crate) fn getenv(&self, name: &CStr) -> *const c_char {
        let name = name.to_bytes();
        let Some(i) = self.find_variable(name) else {
            return ptr::null();
        };
        // SAFETY: the name and a `=` are in front of the value.
        unsafe { self.environment.borrow()[i].as_ptr().add(name.len() + 1) }
    }

    /// The value of a variable.
    pub(crate) fn variable(&self, name: &[u8]) -> Option<Vec<u8>> {
        let i = self.find_variable(name)?;
        Some(self.environment.borrow()[i].bytes()[name.len() + 1..].to_vec())
    }

    /// `pam_getenvlist()`
    pub(crate) fn environment(&self) -> Vec<Vec<u8>> {
        let e = self.environment.borrow();
        e.iter().map(|v| v.bytes().to_vec()).collect()
    }

    /// `pam_get_data()`
    pub(crate) fn data(&self, name: &CStr) -> Result<*const c_void, c_int> {
        if !self.from_module.get() {
            return Err(PAM_SYSTEM_ERR);
        }
        let data = self.data.borrow();
        let found = data.iter().find(|d| *d.name == *name);
        found.map(|d| d.data.cast_const()).ok_or(PAM_NO_MODULE_DATA)
    }

    /// `pam_set_data()`
    ///
    /// # Safety
    ///
    /// The function has to be the right one for the data.
    pub(crate) unsafe fn set_data(
        &self,
        name: &CStr,
        data: *mut c_void,
        cleanup: Option<PamCleanup>,
    ) -> c_int {
        if !self.from_module.get() {
            return PAM_SYSTEM_ERR;
        }
        let position = |list: &[Data]| list.iter().position(|d| *d.name == *name);
        let old = {
            let list = self.data.borrow();
            position(&list).map(|i| (list[i].data, list[i].cleanup))
        };
        if let Some((old, Some(old_cleanup))) = old {
            // SAFETY: whoever has set the data has set the function for it.
            unsafe { old_cleanup(self.as_ptr(), old, PAM_DATA_REPLACE | PAM_SUCCESS) };
        }
        let mut list = self.data.borrow_mut();
        if let Some(i) = position(&list) {
            (list[i].data, list[i].cleanup) = (data, cleanup);
        } else {
            let name = name.to_owned();
            list.push(Data {
                name,
                data,
                cleanup,
            });
        }
        PAM_SUCCESS
    }

    /// `_pam_free_data()`: the last one that was set is the first one to go.
    fn free_data(&self, status: c_int) {
        loop {
            // A function may ask for other data, or set some.
            let Some(d) = self.data.borrow_mut().pop() else {
                return;
            };
            if let Some(cleanup) = d.cleanup {
                // SAFETY: whoever has set the data has set the function for it.
                unsafe { cleanup(self.as_ptr(), d.data, status) };
            }
        }
    }

    /// `pam_end()`
    pub(crate) fn end(self: Box<Self>, status: c_int) {
        crate::dispatch::log_end(&self);
        self.free_data(status);
    }

    pub(crate) fn can_converse(&self) -> bool {
        // SAFETY: as below.
        unsafe { *self.conversation.get() }.conv.is_some()
    }

    /// Asks the program something, or tells it. Returns the answer, which comes from malloc().
    pub(crate) fn converse(&self, style: c_int, text: &CStr) -> (c_int, Option<PamResponse>) {
        // SAFETY: nobody writes to it now.
        let conv = unsafe { *self.conversation.get() };
        let Some(function) = conv.conv else {
            return (PAM_SYSTEM_ERR, None);
        };
        let message = PamMessage {
            msg_style: style,
            msg: text.as_ptr(),
        };
        let messages = &raw const message;
        let mut response: *mut PamResponse = ptr::null_mut();
        // SAFETY: one message, and room for the pointer to one response. The data belongs to the function.
        let r = unsafe { function(1, &raw const messages, &raw mut response, conv.appdata_ptr) };
        if response.is_null() {
            return (r, None);
        }
        // SAFETY: one response from malloc(), which is ours now.
        let answer = unsafe { response.read() };
        // SAFETY: as above.
        unsafe { libc::free(response.cast()) };
        if r != PAM_SUCCESS {
            let message = "unexpected response from failed conversation function";
            self.log(LOG_WARNING, message);
        }
        (r, Some(answer))
    }

    /// `pam_get_user()`
    pub(crate) fn user(&self, prompt: Option<&CStr>) -> Result<*const c_char, c_int> {
        let user = self.user.as_ptr();
        if !user.is_null() {
            return Ok(user);
        }
        let failed = self.questions.failed.get();
        if failed != PAM_SUCCESS {
            return Err(failed);
        }
        let prompt = match (prompt, self.user_prompt.0.borrow().as_ref()) {
            (Some(p), _) => Secret::from(p),
            (None, Some(p)) => Secret(p.0.to_vec().into()),
            (None, None) => Secret::from(c"login:"),
        };
        if let Some(before) = self.questions.waiting.take()
            && before.bytes() != prompt.bytes()
        {
            self.log(LOG_ERR, "pam_get_user: resumed with different prompt");
            self.questions.waiting.replace(Some(before));
            return Err(PAM_ABORT);
        }

        let text = CString::new(prompt.bytes()).map_err(|_nul| PAM_CONV_ERR)?;
        let (r, answer) = self.converse(PAM_PROMPT_ECHO_ON, &text);
        let answer = answer.map(Answer);
        let text = answer
            .as_ref()
            .map_or(ptr::null(), |a| a.0.resp.cast_const());
        match r {
            PAM_CONV_AGAIN => {
                self.questions.waiting.replace(Some(prompt));
                Err(r)
            }
            PAM_SUCCESS if !text.is_null() => {
                // SAFETY: the function has returned a string.
                unsafe { self.set_item(PAM_USER, text.cast()) };
                Ok(self.user.as_ptr())
            }
            _ => {
                if r == PAM_SUCCESS && answer.is_some() {
                    let message = "unexpected response from failed conversation function";
                    self.log(LOG_WARNING, message);
                }
                let r = match r {
                    PAM_BUF_ERR => PAM_BUF_ERR,
                    _ => PAM_CONV_ERR,
                };
                self.questions.failed.set(r);
                Err(r)
            }
        }
    }

    /// The option of the module that is running, `Some("")` if it has no value.
    pub(crate) fn option(&self, name: &[u8]) -> Option<CString> {
        let current = self.current.borrow();
        let args = &current.as_ref()?.entry.args;
        args.iter()
            .filter_map(|a| a.to_bytes().strip_prefix(name))
            .find_map(|rest| match rest {
                [] => Some(CString::default()),
                [b'=', value @ ..] => CString::new(value).ok(),
                _ => None,
            })
    }
}

/// An answer, which is overwritten when nobody needs it any more.
pub(crate) struct Answer(pub(crate) PamResponse);

impl Drop for Answer {
    fn drop(&mut self) {
        // SAFETY: NULL or a string from malloc(), which is ours.
        unsafe { free_string(self.0.resp) };
    }
}

/// `pam_overwrite_string()` and `free()`
///
/// # Safety
///
/// The pointer has to be NULL or a string from malloc() that belongs to the caller.
pub(crate) unsafe fn free_string(p: *mut c_char) {
    if !p.is_null() {
        // SAFETY: up to the caller.
        let n = unsafe { libc::strlen(p) };
        // SAFETY: as long as the string is.
        unsafe { libc::explicit_bzero(p.cast(), n) };
        // SAFETY: up to the caller.
        unsafe { libc::free(p.cast()) };
    }
}
