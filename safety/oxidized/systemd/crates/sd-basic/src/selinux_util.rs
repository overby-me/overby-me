//! `src/shared/selinux-util.c`: labels of files, sockets and processes after the policy of SELinux.
//!
//! Without [`HAVE_SELINUX`] nothing here does anything, as in a build of upstream's with -Dselinux=disabled.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_ushort, c_void};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::ptr::{NonNull, null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI8, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use nix::fcntl::{OFlag, openat};
use nix::sys::stat::{Mode, fstat};

use crate::chase::{ChaseFlags, chaseat, chaseat_fd, chaseat_prefix_root};
use crate::config::HAVE_SELINUX;
use crate::dlfcn_util::take_string;
use crate::env_file::parse_env_file_fd;
use crate::errno::{errno_is_not_supported, errno_is_privilege};
use crate::fd_util::{AT_FDCWD, fd_get_path, format_proc_fd_path};
use crate::label_util::{LabelFixFlags, LabelOps, label_ops_set};
use crate::log::{LOG_DEBUG, LOG_ERR, log_get_max_level};
use crate::path_util::{
    filename_is_valid, path_is_absolute, path_join, path_make_absolute_cwd, path_startswith,
};
use crate::smack_util::mac_smack_use;
use crate::socket_address::{Sockaddr, bind};
use crate::string_util::strna;
use crate::time::{format_timespan, now};
use crate::{Errno, Result, dlsym_table};

const SELABEL_CTX_FILE: c_uint = 0;
const SELINUX_CB_LOG: c_int = 0;

/// `union selinux_callback`, all of whose members are function pointers.
pub type SelinuxCallback = *const c_void;

dlsym_table! {
    pub struct LibSelinux("libselinux.so.1") {
        avc_open: fn(*const c_void, c_uint) -> c_int,
        context_free: fn(*mut c_void),
        context_new: fn(*const c_char) -> *mut c_void,
        context_range_get: fn(*mut c_void) -> *const c_char,
        context_range_set: fn(*mut c_void, *const c_char) -> c_int,
        context_str: fn(*mut c_void) -> *const c_char,
        fgetfilecon_raw: fn(c_int, *mut *mut c_char) -> c_int,
        fini_selinuxmnt: fn(),
        freecon: fn(*mut c_char),
        getcon_raw: fn(*mut *mut c_char) -> c_int,
        getfilecon_raw: fn(*const c_char, *mut *mut c_char) -> c_int,
        getpeercon_raw: fn(c_int, *mut *mut c_char) -> c_int,
        getpidcon_raw: fn(libc::pid_t, *mut *mut c_char) -> c_int,
        is_selinux_enabled: fn() -> c_int,
        security_compute_create_raw: fn(*const c_char, *const c_char, c_ushort, *mut *mut c_char) -> c_int,
        security_getenforce: fn() -> c_int,
        selabel_close: fn(*mut c_void),
        selabel_lookup_raw: fn(*mut c_void, *mut *mut c_char, *const c_char, c_int) -> c_int,
        selabel_open: fn(c_uint, *const c_void, c_uint) -> *mut c_void,
        selinux_check_access: fn(*const c_char, *const c_char, *const c_char, *const c_char, *mut c_void) -> c_int,
        selinux_getenforcemode: fn(*mut c_int) -> c_int,
        selinux_init_load_policy: fn(*mut c_int) -> c_int,
        selinux_path: fn() -> *const c_char,
        selinux_policy_root: fn() -> *const c_char,
        selinux_set_callback: fn(c_int, SelinuxCallback),
        selinux_set_policy_root: fn(*const c_char) -> c_int,
        selinux_status_close: fn(),
        selinux_status_getenforce: fn() -> c_int,
        selinux_status_open: fn(c_int) -> c_int,
        selinux_status_policyload: fn() -> c_int,
        setcon_raw: fn(*const c_char) -> c_int,
        setexeccon_raw: fn(*const c_char) -> c_int,
        setfilecon_raw: fn(*const c_char, *const c_char) -> c_int,
        setfscreatecon_raw: fn(*const c_char) -> c_int,
        setsockcreatecon_raw: fn(*const c_char) -> c_int,
        string_to_security_class: fn(*const c_char) -> c_ushort,
    }
}

pub fn dlopen_libselinux(log_level: i32) -> Result<&'static LibSelinux> {
    if !HAVE_SELINUX {
        log_full!(log_level, "libselinux support is not compiled in.");
        return Err(Errno::EOPNOTSUPP);
    }
    LibSelinux::get(log_level)
}

/// `log_selinux_enforcing_errno()`: a failure only counts if the policy is enforced. Evaluates to a `Result<()>`.
#[macro_export]
macro_rules! log_selinux_enforcing_errno {
    ($e:expr, $($arg:tt)+) => {{
        let enforcing = $crate::selinux_util::mac_selinux_enforcing();
        let level = if enforcing { $crate::log::LOG_ERR } else { $crate::log::LOG_WARNING };
        let e = $crate::log_full_errno!(level, $e, $($arg)+);
        if enforcing { Err(e) } else { Ok(()) }
    }};
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_e| Errno::EINVAL)
}

/// The errno of a call that has returned something negative.
fn check(r: c_int) -> Result {
    Errno::result(if r < 0 { -1 } else { 0 }).map(drop)
}

impl LibSelinux {
    /// A context that the library hands out through a pointer. `None` if there is none, even though it succeeded.
    fn context(
        &self,
        get: impl FnOnce(&Self, *mut *mut c_char) -> c_int,
    ) -> Result<Option<String>> {
        let mut con = null_mut();
        check(get(self, &raw mut con))?;
        // SAFETY: NULL or a string from malloc() that is ours, as freecon() is free().
        Ok(unsafe { take_string(con) })
    }

    pub fn getcon(&self) -> Result<Option<String>> {
        // SAFETY: the pointer is valid for the call.
        self.context(|lib, con| unsafe { (lib.getcon_raw)(con) })
    }

    pub fn getfilecon(&self, path: &str) -> Result<Option<String>> {
        let path = cstring(path)?;
        // SAFETY: a string, and a pointer that is valid for the call.
        self.context(|lib, con| unsafe { (lib.getfilecon_raw)(path.as_ptr(), con) })
    }

    pub fn fgetfilecon(&self, fd: BorrowedFd) -> Result<Option<String>> {
        // SAFETY: the pointer is valid for the call.
        self.context(|lib, con| unsafe { (lib.fgetfilecon_raw)(fd.as_raw_fd(), con) })
    }

    pub fn getpeercon(&self, fd: BorrowedFd) -> Result<Option<String>> {
        // SAFETY: the pointer is valid for the call.
        self.context(|lib, con| unsafe { (lib.getpeercon_raw)(fd.as_raw_fd(), con) })
    }

    pub fn getpidcon(&self, pid: libc::pid_t) -> Result<Option<String>> {
        // SAFETY: the pointer is valid for the call.
        self.context(|lib, con| unsafe { (lib.getpidcon_raw)(pid, con) })
    }

    pub fn setcon(&self, label: &str) -> Result {
        let label = cstring(label)?;
        // SAFETY: a string.
        check(unsafe { (self.setcon_raw)(label.as_ptr()) })
    }

    pub fn setexeccon(&self, label: &str) -> Result {
        let label = cstring(label)?;
        // SAFETY: a string.
        check(unsafe { (self.setexeccon_raw)(label.as_ptr()) })
    }

    fn setfilecon(&self, path: &str, label: &str) -> Result {
        let (path, label) = (cstring(path)?, cstring(label)?);
        // SAFETY: two strings.
        check(unsafe { (self.setfilecon_raw)(path.as_ptr(), label.as_ptr()) })
    }

    /// What this thread creates in file systems from now on. `None` leaves it to the policy.
    fn setfscreatecon(&self, label: Option<&str>) -> Result {
        let label = label.map(cstring).transpose()?;
        // SAFETY: a string or NULL.
        check(unsafe { (self.setfscreatecon_raw)(label.as_deref().map_or(null(), CStr::as_ptr)) })
    }

    fn setsockcreatecon(&self, label: Option<&str>) -> Result {
        let label = label.map(cstring).transpose()?;
        // SAFETY: a string or NULL.
        check(unsafe { (self.setsockcreatecon_raw)(label.as_deref().map_or(null(), CStr::as_ptr)) })
    }

    /// The context of a process with the first context that executes a file with the second one.
    fn compute_process(&self, scon: &str, tcon: Option<&str>) -> Result<String> {
        // SAFETY: a string.
        let sclass = unsafe { (self.string_to_security_class)(c"process".as_ptr()) };
        if sclass == 0 {
            return Err(Errno::ENOSYS);
        }
        let scon = cstring(scon)?;
        let tcon = tcon.map(cstring).transpose()?;
        let tcon = tcon.as_deref().map_or(null(), CStr::as_ptr);
        // SAFETY: strings, for which the library also takes NULL, and a pointer that is valid for the call.
        self.context(|lib, con| unsafe {
            (lib.security_compute_create_raw)(scon.as_ptr(), tcon, sclass, con)
        })?
        .ok_or(Errno::EOPNOTSUPP)
    }

    /// The path of the policy's root, e.g. "/etc/selinux/".
    pub fn selinux_path(&self) -> String {
        // SAFETY: takes nothing.
        let path = unsafe { (self.selinux_path)() };
        // SAFETY: a string that the library keeps.
        let path = unsafe { CStr::from_ptr(path) };
        path.to_string_lossy().into_owned()
    }
}

/// The opened database of file labels, `struct selabel_handle`.
struct SelabelHandle(NonNull<c_void>);

// SAFETY: the library does not care which thread uses a handle, as long as it is one at a time. That is up to the owner.
unsafe impl Send for SelabelHandle {}

impl SelabelHandle {
    fn open(lib: &LibSelinux) -> Result<Self> {
        // SAFETY: no options.
        let hnd = unsafe { (lib.selabel_open)(SELABEL_CTX_FILE, null(), 0) };
        NonNull::new(hnd).map(Self).ok_or_else(Errno::last)
    }

    fn lookup(&self, lib: &LibSelinux, path: &str, mode: libc::mode_t) -> Result<Option<String>> {
        let path = cstring(path)?;
        // SAFETY: the handle is open, the string and the pointer are valid for the call.
        lib.context(|lib, con| unsafe {
            (lib.selabel_lookup_raw)(self.0.as_ptr(), con, path.as_ptr(), mode as c_int)
        })
    }
}

impl Drop for SelabelHandle {
    fn drop(&mut self) {
        if let Ok(lib) = dlopen_libselinux(LOG_DEBUG) {
            // SAFETY: the handle is open, and nobody has it after this.
            unsafe { (lib.selabel_close)(self.0.as_ptr()) };
        }
    }
}

/// The labels of files below another root directory, after the policy that is in there.
pub struct LabelContext {
    label_hnd: Mutex<SelabelHandle>,
    _rfd: OwnedFd,
    root: String,
}

impl std::fmt::Debug for LabelContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LabelContext")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Initialized {
    No,
    Yes,
    /// Once the first label is needed.
    Lazy,
}

struct State {
    initialized: Initialized,
    last_policyload: c_int,
    label_hnd: Option<SelabelHandle>,
}

static CACHED_USE: AtomicI8 = AtomicI8::new(-1);
static HAVE_STATUS_PAGE: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<State> = Mutex::new(State {
    initialized: Initialized::No,
    last_policyload: 0,
    label_hnd: None,
});

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn mac_selinux_label_pre(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    label_context: Option<&LabelContext>,
) -> Result {
    mac_selinux_create_file_prepare_at(dir_fd, path, mode, label_context)
}

fn mac_selinux_label_post(
    _dir_fd: BorrowedFd,
    _path: &str,
    _created: bool,
    label_context: Option<&LabelContext>,
) -> Result {
    if label_context.is_some() {
        if let Ok(lib) = dlopen_libselinux(LOG_DEBUG) {
            let _ = lib.setfscreatecon(None);
        }
    } else {
        mac_selinux_create_file_clear();
    }
    Ok(())
}

const SELINUX_LABEL_OPS: LabelOps = LabelOps {
    pre: Some(mac_selinux_label_pre),
    post: Some(mac_selinux_label_post),
};

pub fn mac_selinux_use() -> bool {
    if !HAVE_SELINUX {
        return false;
    }
    match CACHED_USE.load(Ordering::Relaxed) {
        -1 => {
            let b = dlopen_libselinux(LOG_DEBUG).is_ok_and(|lib| {
                // SAFETY: takes nothing.
                let r = unsafe { (lib.is_selinux_enabled)() };
                r > 0
            });
            CACHED_USE.store(b.into(), Ordering::Relaxed);
            b
        }
        b => b > 0,
    }
}

pub fn mac_selinux_enforcing() -> bool {
    if !HAVE_SELINUX {
        return false;
    }
    let Ok(lib) = dlopen_libselinux(LOG_DEBUG) else {
        return false;
    };
    // The status page saves the system calls.
    let r = if HAVE_STATUS_PAGE.load(Ordering::Relaxed) {
        // SAFETY: takes nothing, and the page is open.
        unsafe { (lib.selinux_status_getenforce)() }
    } else {
        // SAFETY: takes nothing.
        unsafe { (lib.security_getenforce)() }
    };
    r != 0
}

/// Makes [`mac_selinux_use`] look again.
pub fn mac_selinux_retest() {
    CACHED_USE.store(-1, Ordering::Relaxed);
}

fn open_label_db(state: &mut State) -> Result {
    let lib = dlopen_libselinux(LOG_DEBUG)?;
    // SAFETY: takes nothing.
    let heap = || unsafe { libc::mallinfo2() }.uordblks;
    let before = (log_get_max_level() >= LOG_DEBUG).then(|| (heap(), now(libc::CLOCK_MONOTONIC)));

    let hnd = match SelabelHandle::open(lib) {
        Ok(hnd) => hnd,
        Err(e) => {
            return log_selinux_enforcing_errno!(e, "Failed to initialize SELinux labeling handle");
        }
    };

    if let Some((heap_before, time_before)) = before {
        log_debug!(
            "Successfully loaded SELinux database in {}, size on heap is {}K.",
            format_timespan(now(libc::CLOCK_MONOTONIC).saturating_sub(time_before), 0),
            heap().saturating_sub(heap_before).div_ceil(1024)
        );
    }
    state.label_hnd = Some(hnd);
    Ok(())
}

/// Returns whether SELinux is in use. Unless forced, or told to by [`mac_selinux_init_lazy`], does not load the database: at early
/// boot the policy is not there yet.
fn selinux_init(force: bool) -> Result<bool> {
    if !mac_selinux_use() {
        return Ok(false);
    }
    let mut state = state();
    if state.initialized == Initialized::Yes || (!force && state.initialized != Initialized::Lazy) {
        return Ok(true);
    }
    let lib = dlopen_libselinux(LOG_DEBUG)?;
    mac_selinux_disable_logging();

    // SAFETY: takes a number, whether to fall back to netlink.
    match unsafe { (lib.selinux_status_open)(1) } {
        0 => HAVE_STATUS_PAGE.store(true, Ordering::Relaxed),
        1 => log_warning!(
            "selinux_status_open() failed to open the status page, using the netlink fallback."
        ),
        _ => {
            let e = Errno::last();
            if !errno_is_privilege(e) {
                return log_selinux_enforcing_errno!(e, "Failed to open SELinux status page")
                    .map(|()| false);
            }
            log_warning_errno!(
                e,
                "selinux_status_open() with netlink fallback failed, not checking for policy reloads"
            );
        }
    }
    if let Err(e) = open_label_db(&mut state) {
        // SAFETY: takes nothing.
        unsafe { (lib.selinux_status_close)() };
        return Err(e);
    }
    label_ops_set(SELINUX_LABEL_OPS)?;

    // So that mac_selinux_maybe_reload() does not see a change that is none.
    // SAFETY: takes nothing.
    state.last_policyload = unsafe { (lib.selinux_status_policyload)() };
    state.initialized = Initialized::Yes;
    Ok(true)
}

pub fn mac_selinux_init() -> Result {
    selinux_init(true).map(drop)
}

/// The database, which takes long to load, is only loaded for the first label that is needed.
pub fn mac_selinux_init_lazy() {
    if !HAVE_SELINUX {
        return;
    }
    let mut state = state();
    if state.initialized == Initialized::No {
        state.initialized = Initialized::Lazy;
    }
}

pub fn mac_selinux_maybe_reload() {
    if !HAVE_SELINUX || state().initialized == Initialized::No {
        return;
    }
    let Ok(lib) = dlopen_libselinux(LOG_DEBUG) else {
        return;
    };
    // Not selinux_status_updated(3): selinux_check_access(3) calls that itself since libselinux 3.2 and would hide changes from us.
    // SAFETY: takes nothing.
    let policyload = unsafe { (lib.selinux_status_policyload)() };
    if policyload < 0 {
        log_debug_errno!(
            Errno::last(),
            "Failed to get SELinux policyload from status page"
        );
        return;
    }
    let mut state = state();
    if policyload != state.last_policyload {
        log_debug!("SELinux reload {policyload}");
        let _ = open_label_db(&mut state);
        state.last_policyload = policyload;
    }
}

pub fn mac_selinux_finish() {
    if !HAVE_SELINUX {
        return;
    }
    let mut state = state();
    state.label_hnd = None;
    // Not to load the library only to say goodbye.
    if state.initialized == Initialized::Yes
        && let Ok(lib) = dlopen_libselinux(LOG_DEBUG)
    {
        // SAFETY: takes nothing.
        unsafe { (lib.selinux_status_close)() };
    }
    HAVE_STATUS_PAGE.store(false, Ordering::Relaxed);
    state.initialized = Initialized::No;
}

unsafe extern "C" fn selinux_log_glue(_kind: c_int, _fmt: *const c_char, _args: ...) -> c_int {
    0
}

/// The library is silent from now on, we log its failures ourselves.
pub fn mac_selinux_disable_logging() {
    if !HAVE_SELINUX {
        return;
    }
    if let Ok(lib) = dlopen_libselinux(LOG_DEBUG) {
        let glue: unsafe extern "C" fn(c_int, *const c_char, ...) -> c_int = selinux_log_glue;
        // SAFETY: the type of a logging callback in the library's header.
        unsafe { (lib.selinux_set_callback)(SELINUX_CB_LOG, glue as SelinuxCallback) };
    }
}

fn setfilecon_idempotent(lib: &LibSelinux, fd: BorrowedFd, context: &str) -> Result {
    // Through /proc, for O_PATH.
    let path = format_proc_fd_path(fd);
    if lib
        .getfilecon(&path)
        .is_ok_and(|old| old.as_deref() == Some(context))
    {
        return Ok(());
    }
    lib.setfilecon(&path, context)
}

/// What is below the root, with its slash.
fn strip_root_path<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let suffix = path_startswith(path, root)?;
    if suffix.is_empty() {
        return Some("/");
    }
    path.get(path.len() - suffix.len() - 1..)
}

fn selinux_fix_fd(
    fd: BorrowedFd,
    label_path: &str,
    flags: LabelFixFlags,
    label_context: Option<&LabelContext>,
) -> Result {
    let mode = fstat(fd)?.st_mode;
    let lib = dlopen_libselinux(LOG_DEBUG)?;
    let fcon = if let Some(c) = label_context {
        let Some(lookup_path) = strip_root_path(label_path, &c.root) else {
            log_debug!(
                "Path '{label_path}' is not under root '{}', refusing SELinux label fix.",
                c.root
            );
            return Err(Errno::EINVAL);
        };
        match c.lookup(lib, lookup_path, mode) {
            Err(Errno::ENOENT) => return Ok(()),
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Unable to look up intended SELinux security context of {label_path} (looked up as {lookup_path})"
                ));
            }
            Ok(fcon) => fcon,
        }
    } else {
        mac_selinux_maybe_reload();
        match lookup_label(lib, label_path, mode) {
            None | Some(Err(Errno::ENOENT)) => return Ok(()),
            Some(Err(e)) => {
                return log_selinux_enforcing_errno!(
                    e,
                    "Unable to lookup intended SELinux security context of {label_path}"
                );
            }
            Some(Ok(fcon)) => fcon,
        }
    };

    match setfilecon_idempotent(lib, fd, &fcon) {
        Ok(()) => Ok(()),
        Err(e) if errno_is_not_supported(e) => Ok(()),
        Err(Errno::EROFS) if flags.contains(LabelFixFlags::IGNORE_EROFS) => Ok(()),
        // The kernel of this system does not know the context.
        Err(Errno::EINVAL) if label_context.is_some() => {
            log_debug_errno!(
                Errno::EINVAL,
                "Unable to fix SELinux security context of {label_path}, ignoring"
            );
            Ok(())
        }
        Err(e) if label_context.is_some() => Err(log_debug_errno!(
            e,
            "Unable to fix SELinux security context of {label_path}"
        )),
        Err(e) => log_selinux_enforcing_errno!(
            e,
            "Unable to fix SELinux security context of {label_path}"
        ),
    }
}

/// A label that is to be is never NULL: the lookup has failed if there is none.
fn required(label: Result<Option<String>>) -> Result<String> {
    label?.ok_or(Errno::ENOENT)
}

/// `None` if the database is not loaded.
fn lookup_label(lib: &LibSelinux, path: &str, mode: libc::mode_t) -> Option<Result<String>> {
    state()
        .label_hnd
        .as_ref()
        .map(|hnd| required(hnd.lookup(lib, path, mode)))
}

impl LabelContext {
    fn lookup(&self, lib: &LibSelinux, path: &str, mode: libc::mode_t) -> Result<String> {
        let hnd = self
            .label_hnd
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        required(hnd.lookup(lib, path, mode))
    }
}

/// See [`crate::label_util::label_fix_full`].
pub fn mac_selinux_fix_full(
    atfd: BorrowedFd,
    inode_path: Option<&str>,
    label_path: Option<&str>,
    flags: LabelFixFlags,
    label_context: Option<&LabelContext>,
) -> Result {
    if label_context.is_none() && (!selinux_init(false)? || state().label_hnd.is_none()) {
        return Ok(());
    }

    let opened: OwnedFd;
    let inode_fd = match inode_path {
        None => atfd,
        Some(path) => {
            match openat(
                atfd,
                path,
                OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_PATH,
                Mode::empty(),
            ) {
                Err(Errno::ENOENT) if flags.contains(LabelFixFlags::IGNORE_ENOENT) => return Ok(()),
                r => opened = r?,
            }
            opened.as_fd()
        }
    };
    match label_path.or(inode_path.filter(|p| path_is_absolute(p))) {
        Some(label_path) => selinux_fix_fd(inode_fd, label_path, flags, label_context),
        None => selinux_fix_fd(inode_fd, &fd_get_path(inode_fd)?, flags, label_context),
    }
}

pub fn mac_selinux_apply(path: &str, label: &str) -> Result {
    if !selinux_init(false)? {
        return Ok(());
    }
    dlopen_libselinux(LOG_DEBUG)?
        .setfilecon(path, label)
        .or_else(|e| {
            log_selinux_enforcing_errno!(
                e,
                "Failed to set SELinux security context {label} on path {path}"
            )
        })
}

pub fn mac_selinux_apply_fd(fd: BorrowedFd, path: Option<&str>, label: &str) -> Result {
    if !selinux_init(false)? {
        return Ok(());
    }
    setfilecon_idempotent(dlopen_libselinux(LOG_DEBUG)?, fd, label).or_else(|e| {
        log_selinux_enforcing_errno!(
            e,
            "Failed to set SELinux security context {label} on path {}",
            strna(path)
        )
    })
}

/// `EOPNOTSUPP` if SELinux is not in use.
fn insist_on_use() -> Result<&'static LibSelinux> {
    if selinux_init(false)? {
        dlopen_libselinux(LOG_DEBUG)
    } else {
        Err(Errno::EOPNOTSUPP)
    }
}

/// The label a socket needs so that the program can use it.
pub fn mac_selinux_get_create_label_from_exe(exe: &str) -> Result<String> {
    let lib = insist_on_use()?;
    let mycon = lib.getcon()?.ok_or(Errno::EOPNOTSUPP)?;
    let fcon = lib.getfilecon(exe)?.ok_or(Errno::EOPNOTSUPP)?;
    lib.compute_process(&mycon, Some(&fcon))
}

pub fn mac_selinux_get_our_label() -> Result<String> {
    insist_on_use()?.getcon()?.ok_or(Errno::EOPNOTSUPP)
}

pub fn mac_selinux_get_peer_label(socket_fd: BorrowedFd) -> Result<String> {
    insist_on_use()?
        .getpeercon(socket_fd)?
        .ok_or(Errno::EOPNOTSUPP)
}

/// `context_t`: a context in its parts.
struct Context<'a>(&'a LibSelinux, NonNull<c_void>);

impl<'a> Context<'a> {
    fn new(lib: &'a LibSelinux, con: &str) -> Result<Self> {
        let con = cstring(con)?;
        // SAFETY: a string.
        let c = unsafe { (lib.context_new)(con.as_ptr()) };
        NonNull::new(c).map(|c| Self(lib, c)).ok_or(Errno::ENOMEM)
    }

    fn range(&self) -> Result<CString> {
        // SAFETY: the context is valid.
        let range = unsafe { (self.0.context_range_get)(self.1.as_ptr()) };
        if range.is_null() {
            return Err(Errno::last());
        }
        // SAFETY: not NULL, and so a string that belongs to the context.
        Ok(unsafe { CStr::from_ptr(range) }.to_owned())
    }

    fn set_range(&mut self, range: &CStr) -> Result {
        // SAFETY: the context and the string are valid.
        if unsafe { (self.0.context_range_set)(self.1.as_ptr(), range.as_ptr()) } == 0 {
            Ok(())
        } else {
            Err(Errno::last())
        }
    }

    fn to_label(&self) -> Result<String> {
        // SAFETY: the context is valid.
        let con = unsafe { (self.0.context_str)(self.1.as_ptr()) };
        if con.is_null() {
            return Err(Errno::ENOMEM);
        }
        // SAFETY: not NULL, and so a string that belongs to the context.
        Ok(unsafe { CStr::from_ptr(con) }
            .to_string_lossy()
            .into_owned())
    }
}

impl Drop for Context<'_> {
    fn drop(&mut self) {
        // SAFETY: nobody has the context after this.
        unsafe { (self.0.context_free)(self.1.as_ptr()) };
    }
}

/// A context for the program with the sensitivity of the peer.
///
/// With `exec_label` the kernel refuses with `EINVAL`, as in upstream, where the label of the program is missing then.
pub fn mac_selinux_get_child_mls_label(
    socket_fd: BorrowedFd,
    exe: &str,
    exec_label: Option<&str>,
) -> Result<String> {
    let lib = insist_on_use()?;
    let mycon = lib.getcon()?.ok_or(Errno::EOPNOTSUPP)?;
    let peercon = lib.getpeercon(socket_fd)?.ok_or(Errno::EOPNOTSUPP)?;
    let fcon = match exec_label {
        Some(_) => None,
        None => Some(lib.getfilecon(exe)?.ok_or(Errno::EOPNOTSUPP)?),
    };
    let mut bcon = Context::new(lib, &mycon)?;
    let pcon = Context::new(lib, &peercon)?;
    bcon.set_range(&pcon.range()?)?;
    lib.compute_process(&bcon.to_label()?, fcon.as_deref())
}

/// The path of what is to be created, which is relative to the descriptor or the inode of that itself.
fn absolute_path(dir_fd: BorrowedFd, path: &str) -> Result<String> {
    if path_is_absolute(path) {
        return Ok(path.to_owned());
    }
    let dir = fd_get_path(dir_fd)?;
    Ok(if path.is_empty() {
        dir
    } else {
        path_join(&[&dir, path])
    })
}

fn selinux_create_file_prepare_context(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    c: &LabelContext,
) -> Result {
    let path = absolute_path(dir_fd, path)?;
    let Some(lookup_path) = strip_root_path(&path, &c.root) else {
        log_debug!(
            "Path '{path}' is not under root '{}', refusing SELinux labeling.",
            c.root
        );
        return Err(Errno::EINVAL);
    };
    let lib = dlopen_libselinux(LOG_DEBUG)?;
    let filecon = match c.lookup(lib, lookup_path, mode) {
        Err(Errno::ENOENT) => return Ok(()),
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to determine SELinux security context for {path} (looked up as {lookup_path})"
            ));
        }
        Ok(filecon) => filecon,
    };
    match lib.setfscreatecon(Some(&filecon)) {
        // The kernel of this system does not know the context.
        Err(Errno::EINVAL) => {
            log_debug_errno!(
                Errno::EINVAL,
                "Failed to set SELinux security context {filecon} for {path}, ignoring"
            );
            Ok(())
        }
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to set SELinux security context {filecon} for {path}"
        )),
        Ok(()) => Ok(()),
    }
}

/// What this thread creates gets the label that the policy has for this path, until [`mac_selinux_create_file_clear`].
pub fn mac_selinux_create_file_prepare_at(
    dir_fd: BorrowedFd,
    path: &str,
    mode: libc::mode_t,
    label_context: Option<&LabelContext>,
) -> Result {
    if let Some(c) = label_context {
        return selinux_create_file_prepare_context(dir_fd, path, mode, c);
    }
    if !selinux_init(false)? || state().label_hnd.is_none() {
        return Ok(());
    }
    let abspath = absolute_path(dir_fd, path)?;
    mac_selinux_maybe_reload();
    let lib = dlopen_libselinux(LOG_DEBUG)?;
    let filecon = match lookup_label(lib, &abspath, mode) {
        None | Some(Err(Errno::ENOENT)) => return Ok(()),
        Some(Err(e)) => {
            return log_selinux_enforcing_errno!(
                e,
                "Failed to determine SELinux security context for {abspath}"
            );
        }
        Some(Ok(filecon)) => filecon,
    };
    lib.setfscreatecon(Some(&filecon)).or_else(|e| {
        log_selinux_enforcing_errno!(
            e,
            "Failed to set SELinux security context {filecon} for {abspath}"
        )
    })
}

pub fn mac_selinux_create_file_prepare(
    path: &str,
    mode: libc::mode_t,
    label_context: Option<&LabelContext>,
) -> Result {
    mac_selinux_create_file_prepare_at(AT_FDCWD, path, mode, label_context)
}

/// The same with a label that is known.
pub fn mac_selinux_create_file_prepare_label(path: Option<&str>, label: Option<&str>) -> Result {
    let Some(label) = label else {
        return Ok(());
    };
    if !selinux_init(false)? {
        return Ok(());
    }
    dlopen_libselinux(LOG_DEBUG)?
        .setfscreatecon(Some(label))
        .or_else(|e| {
            log_selinux_enforcing_errno!(
                e,
                "Failed to set specified SELinux security context '{label}' for '{}'",
                strna(path)
            )
        })
}

pub fn mac_selinux_create_file_clear() {
    if selinux_init(false) == Ok(true)
        && let Ok(lib) = dlopen_libselinux(LOG_DEBUG)
    {
        let _ = lib.setfscreatecon(None);
    }
}

/// The label of the sockets this thread creates until [`mac_selinux_create_socket_clear`].
pub fn mac_selinux_create_socket_prepare(label: &str) -> Result {
    if !selinux_init(false)? {
        return Ok(());
    }
    dlopen_libselinux(LOG_DEBUG)?
        .setsockcreatecon(Some(label))
        .or_else(|e| {
            log_selinux_enforcing_errno!(
                e,
                "Failed to set SELinux security context {label} for sockets"
            )
        })
}

pub fn mac_selinux_create_socket_clear() {
    if selinux_init(false) == Ok(true)
        && let Ok(lib) = dlopen_libselinux(LOG_DEBUG)
    {
        let _ = lib.setsockcreatecon(None);
    }
}

/// Binds a socket, whose inode in the file system gets the label that the policy has for it.
pub fn mac_selinux_bind(fd: BorrowedFd, addr: &Sockaddr) -> Result {
    // Neither the unnamed ones nor those in the abstract namespace have an inode.
    let path = match addr {
        Sockaddr::Unix(path) if path.first().is_some_and(|b| *b != 0) => {
            let len = path.iter().position(|b| *b == 0).unwrap_or(path.len());
            String::from_utf8_lossy(&path[..len])
        }
        _ => return bind(fd, addr),
    };
    let mut context_changed = None;
    if selinux_init(false) == Ok(true) && state().label_hnd.is_some() {
        mac_selinux_maybe_reload();
        let lib = dlopen_libselinux(LOG_DEBUG)?;
        let abspath = path_make_absolute_cwd(&path)?;
        match lookup_label(lib, &abspath, libc::S_IFSOCK) {
            None | Some(Err(Errno::ENOENT)) => {}
            Some(Err(e)) => log_selinux_enforcing_errno!(
                e,
                "Failed to determine SELinux security context for {path}"
            )?,
            Some(Ok(fcon)) => match lib.setfscreatecon(Some(&fcon)) {
                Ok(()) => context_changed = Some(lib),
                Err(e) => log_selinux_enforcing_errno!(
                    e,
                    "Failed to set SELinux security context {fcon} for {path}"
                )?,
            },
        }
    }
    let r = bind(fd, addr);
    if let Some(lib) = context_changed {
        let _ = lib.setfscreatecon(None);
    }
    r
}

/// The root of the policy that a system in another directory has.
fn get_selinux_policy_root(rfd: BorrowedFd, root: &str) -> Result<Option<String>> {
    let missing = |e| matches!(e, Errno::ENOENT | Errno::ENOTDIR);
    let mut policytype = String::new();
    for config in ["/etc/selinux/config", "/usr/lib/selinux/config"] {
        let fd = match chaseat_fd(rfd, rfd, config, ChaseFlags::MUST_BE_REGULAR) {
            Err(e) if missing(e) || e == Errno::EISDIR => continue,
            r => r.map_err(|e| {
                log_debug_errno!(e, "Failed to resolve SELinux config path in root '{root}'")
            })?,
        };
        match parse_env_file_fd(fd.as_fd(), config, ["SELINUXTYPE"]) {
            Err(Errno::ENOENT) => {}
            r => {
                let [value] = r.map_err(|e| {
                    log_debug_errno!(
                        e,
                        "Failed to parse SELinux config '{config}' in root '{root}'"
                    )
                })?;
                policytype = value.unwrap_or_default();
            }
        }
        if !policytype.is_empty() {
            break;
        }
    }
    if policytype.is_empty() {
        log_debug!(
            "No SELINUXTYPE configured in alternate root '{root}', skipping label context setup."
        );
        return Ok(None);
    }
    if !filename_is_valid(&policytype) {
        log_debug!(
            "SELINUXTYPE '{policytype}' in alternate root '{root}' is not a valid filename."
        );
        return Err(Errno::EINVAL);
    }

    for policy_dir in ["/etc/selinux", "/usr/share/selinux"] {
        let policy_subdir = path_join(&[policy_dir, &policytype]);
        let p = match chaseat(rfd, rfd, &policy_subdir, ChaseFlags::MUST_BE_DIRECTORY) {
            Err(e) if missing(e) => continue,
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to resolve policy directory '{policy_subdir}' in root '{root}'"
                );
                continue;
            }
            Ok(c) => c.path,
        };
        // The library opens it with fopen(), which would follow links out of the root.
        let fc_subpath = path_join(&[&policy_subdir, "contexts/files/file_contexts"]);
        match chaseat_fd(rfd, rfd, &fc_subpath, ChaseFlags::MUST_BE_REGULAR) {
            Err(e) if missing(e) => {
                log_debug_errno_field!(
                    e,
                    "file_contexts not found at '{fc_subpath}' in root '{root}', skipping."
                );
            }
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to resolve file_contexts '{fc_subpath}' in root '{root}'"
                );
            }
            Ok(_) => return chaseat_prefix_root(&p, Some(root)).map(Some),
        }
    }
    log_debug!(
        "SELinux policy directory for type '{policytype}' not found in alternate root '{root}', skipping."
    );
    Ok(None)
}

/// `None` if there is no policy in this directory. That of the running system needs no context.
pub fn mac_selinux_label_context_new(root: &str) -> Result<Option<LabelContext>> {
    if !HAVE_SELINUX || mac_smack_use() {
        return Ok(None);
    }
    let lib = dlopen_libselinux(LOG_ERR)?;
    mac_selinux_disable_logging();

    let chased = chaseat(AT_FDCWD, AT_FDCWD, root, ChaseFlags::MUST_BE_DIRECTORY)
        .map_err(|e| log_debug_errno!(e, "Failed to open root directory '{root}'"))?;
    let canonical_root = chased.path.clone();
    let rfd = chased.into_fd()?;
    let Some(policyroot) = get_selinux_policy_root(rfd.as_fd(), root)? else {
        return Ok(None);
    };

    // The database is read when it is opened, so the library can have its own root back right after that.
    // SAFETY: takes nothing.
    let saved_policy_root = unsafe { (lib.selinux_policy_root)() };
    let saved_policy_root = (!saved_policy_root.is_null()).then(|| {
        // SAFETY: a string, which the next call of selinux_set_policy_root() frees.
        unsafe { CStr::from_ptr(saved_policy_root) }.to_owned()
    });
    let c_policyroot = cstring(&policyroot)?;
    // SAFETY: a string.
    check(unsafe { (lib.selinux_set_policy_root)(c_policyroot.as_ptr()) })
        .map_err(|e| log_debug_errno!(e, "Failed to set SELinux policy root to '{policyroot}'"))?;
    let hnd = SelabelHandle::open(lib);
    if let Some(p) = saved_policy_root {
        // SAFETY: a string.
        unsafe { (lib.selinux_set_policy_root)(p.as_ptr()) };
    }
    let hnd = hnd.map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to open SELinux label database for alternate root '{root}'"
        )
    })?;

    match label_ops_set(SELINUX_LABEL_OPS) {
        Ok(()) | Err(Errno::EBUSY) => {}
        Err(e) => return Err(e),
    }
    Ok(Some(LabelContext {
        label_hnd: Mutex::new(hnd),
        _rfd: rfd,
        root: canonical_root,
    }))
}

#[cfg(test)]
#[path = "tests/selinux_util.rs"]
mod tests;
