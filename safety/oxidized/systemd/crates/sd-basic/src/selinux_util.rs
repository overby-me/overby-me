//! `src/shared/selinux-util.c`: labels of files, sockets and processes after the policy of SELinux.
//!
//! Without [`HAVE_SELINUX`] nothing here does anything, as in a build of upstream's with -Dselinux=disabled.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicI8, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use nix::fcntl::{OFlag, openat};
use nix::sys::stat::{Mode, fstat};

use crate::chase::{ChaseFlags, chaseat, chaseat_fd, chaseat_prefix_root};
use crate::config::HAVE_SELINUX;
use crate::env_file::parse_env_file_fd;
use crate::errno::{errno_is_not_supported, errno_is_privilege};
use crate::fd_util::{AT_FDCWD, fd_get_path, format_proc_fd_path};
use crate::label_util::{LabelFixFlags, LabelOps, label_ops_set};
use crate::log::{LOG_DEBUG, log_get_max_level};
use crate::path_util::{
    filename_is_valid, path_is_absolute, path_join, path_make_absolute_cwd, path_startswith,
};
use crate::selinux::{
    self, Context, FileContexts, getcon, getfilecon, getpeercon, setfilecon, setfscreatecon,
    setsockcreatecon,
};
use crate::smack_util::mac_smack_use;
use crate::socket_address::{Sockaddr, bind};
use crate::string_util::strna;
use crate::time::{format_timespan, now};
use crate::{Errno, Result};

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

/// The context of a process with the first context that executes a file with the second one.
fn compute_process(scon: &str, tcon: &str) -> Result<String> {
    selinux::security_compute_create(scon, tcon, "process").map_err(|e| {
        if e == Errno::EINVAL && !selinux::class_is_known("process") {
            Errno::ENOSYS
        } else {
            e
        }
    })
}

/// The labels of files below another root directory, after the policy that is in there.
pub struct LabelContext {
    label_hnd: FileContexts,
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
    last_policyload: Option<u32>,
    label_hnd: Option<FileContexts>,
}

static CACHED_USE: AtomicI8 = AtomicI8::new(-1);
static HAVE_STATUS_PAGE: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<State> = Mutex::new(State {
    initialized: Initialized::No,
    last_policyload: None,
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
        let _ = setfscreatecon(None);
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
            let b = selinux::is_selinux_enabled();
            CACHED_USE.store(b.into(), Ordering::Relaxed);
            b
        }
        b => b > 0,
    }
}

/// Before the root directory becomes another one, whose `/sys` may say something else.
pub fn mac_selinux_prepare() {
    if HAVE_SELINUX {
        selinux::prepare();
    }
}

pub fn mac_selinux_enforcing() -> bool {
    if !HAVE_SELINUX {
        return false;
    }
    // The status page saves the system calls.
    let enforcing = if HAVE_STATUS_PAGE.load(Ordering::Relaxed) {
        selinux::selinux_status_getenforce()
    } else {
        selinux::security_getenforce()
    };
    enforcing.unwrap_or(true)
}

/// Makes [`mac_selinux_use`] look again.
pub fn mac_selinux_retest() {
    CACHED_USE.store(-1, Ordering::Relaxed);
}

fn open_label_db(state: &mut State) -> Result {
    // SAFETY: takes nothing.
    let heap = || unsafe { libc::mallinfo2() }.uordblks;
    let before = (log_get_max_level() >= LOG_DEBUG).then(|| (heap(), now(libc::CLOCK_MONOTONIC)));

    let hnd = match FileContexts::open(&selinux::selinux_policy_root()) {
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
    mac_selinux_disable_logging();

    match selinux::selinux_status_open(true) {
        Ok(true) => HAVE_STATUS_PAGE.store(true, Ordering::Relaxed),
        Ok(false) => log_warning!(
            "selinux_status_open() failed to open the status page, using the netlink fallback."
        ),
        Err(e) => {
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
        selinux::selinux_status_close();
        return Err(e);
    }
    label_ops_set(SELINUX_LABEL_OPS)?;

    // So that mac_selinux_maybe_reload() does not see a change that is none.
    state.last_policyload = selinux::selinux_status_policyload().ok();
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
    // Not selinux_status_updated(3): selinux_check_access(3) calls that itself since libselinux 3.2 and would hide changes from us.
    let policyload = match selinux::selinux_status_policyload() {
        Ok(n) => n,
        Err(e) => {
            log_debug_errno!(e, "Failed to get SELinux policyload from status page");
            return;
        }
    };
    let mut state = state();
    if state.last_policyload != Some(policyload) {
        log_debug!("SELinux reload {policyload}");
        let _ = open_label_db(&mut state);
        state.last_policyload = Some(policyload);
    }
}

pub fn mac_selinux_finish() {
    if !HAVE_SELINUX {
        return;
    }
    let mut state = state();
    state.label_hnd = None;
    if state.initialized == Initialized::Yes {
        selinux::selinux_status_close();
    }
    HAVE_STATUS_PAGE.store(false, Ordering::Relaxed);
    state.initialized = Initialized::No;
}

/// Reports about access are dropped from now on.
pub fn mac_selinux_disable_logging() {
    if HAVE_SELINUX {
        selinux::set_log(None);
    }
}

fn setfilecon_idempotent(fd: BorrowedFd, context: &str) -> Result {
    // Through /proc, for O_PATH.
    let path = format_proc_fd_path(fd);
    if getfilecon(&path).is_ok_and(|old| old == context) {
        return Ok(());
    }
    setfilecon(&path, context)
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
    let fcon = if let Some(c) = label_context {
        let Some(lookup_path) = strip_root_path(label_path, &c.root) else {
            log_debug!(
                "Path '{label_path}' is not under root '{}', refusing SELinux label fix.",
                c.root
            );
            return Err(Errno::EINVAL);
        };
        match c.lookup(lookup_path, mode) {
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
        match lookup_label(label_path, mode) {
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

    match setfilecon_idempotent(fd, &fcon) {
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

/// `None` if the database is not loaded.
fn lookup_label(path: &str, mode: libc::mode_t) -> Option<Result<String>> {
    let state = state();
    state.label_hnd.as_ref().map(|hnd| hnd.lookup(path, mode))
}

impl LabelContext {
    fn lookup(&self, path: &str, mode: libc::mode_t) -> Result<String> {
        self.label_hnd.lookup(path, mode)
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
    setfilecon(path, label).or_else(|e| {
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
    setfilecon_idempotent(fd, label).or_else(|e| {
        log_selinux_enforcing_errno!(
            e,
            "Failed to set SELinux security context {label} on path {}",
            strna(path)
        )
    })
}

/// `EOPNOTSUPP` if SELinux is not in use.
fn insist_on_use() -> Result {
    if selinux_init(false)? {
        Ok(())
    } else {
        Err(Errno::EOPNOTSUPP)
    }
}

/// The label a socket needs so that the program can use it.
pub fn mac_selinux_get_create_label_from_exe(exe: &str) -> Result<String> {
    insist_on_use()?;
    let mycon = getcon()?.ok_or(Errno::EOPNOTSUPP)?;
    compute_process(&mycon, &getfilecon(exe)?)
}

pub fn mac_selinux_get_our_label() -> Result<String> {
    insist_on_use()?;
    getcon()?.ok_or(Errno::EOPNOTSUPP)
}

pub fn mac_selinux_get_peer_label(socket_fd: BorrowedFd) -> Result<String> {
    insist_on_use()?;
    getpeercon(socket_fd)
}

/// A context for the program with the sensitivity of the peer.
///
/// With `exec_label` the kernel refuses with `EINVAL`, as in upstream, where the label of the program is missing then.
pub fn mac_selinux_get_child_mls_label(
    socket_fd: BorrowedFd,
    exe: &str,
    exec_label: Option<&str>,
) -> Result<String> {
    insist_on_use()?;
    let mycon = getcon()?.ok_or(Errno::EOPNOTSUPP)?;
    let peercon = getpeercon(socket_fd)?;
    let fcon = match exec_label {
        // What printf() makes of a missing string
        Some(_) => "(null)".to_owned(),
        None => getfilecon(exe)?,
    };
    let mut bcon = Context::new(&mycon)?;
    let range = Context::new(&peercon)?.range();
    // A policy without ranges. C returns -errno without an error, and goes on without a label.
    bcon.set_range(Some(range.ok_or(Errno::from_raw(0))?));
    compute_process(&bcon.to_string(), &fcon)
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
    let filecon = match c.lookup(lookup_path, mode) {
        Err(Errno::ENOENT) => return Ok(()),
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to determine SELinux security context for {path} (looked up as {lookup_path})"
            ));
        }
        Ok(filecon) => filecon,
    };
    match setfscreatecon(Some(&filecon)) {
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
    let filecon = match lookup_label(&abspath, mode) {
        None | Some(Err(Errno::ENOENT)) => return Ok(()),
        Some(Err(e)) => {
            return log_selinux_enforcing_errno!(
                e,
                "Failed to determine SELinux security context for {abspath}"
            );
        }
        Some(Ok(filecon)) => filecon,
    };
    setfscreatecon(Some(&filecon)).or_else(|e| {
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
    setfscreatecon(Some(label)).or_else(|e| {
        log_selinux_enforcing_errno!(
            e,
            "Failed to set specified SELinux security context '{label}' for '{}'",
            strna(path)
        )
    })
}

pub fn mac_selinux_create_file_clear() {
    if selinux_init(false) == Ok(true) {
        let _ = setfscreatecon(None);
    }
}

/// The label of the sockets this thread creates until [`mac_selinux_create_socket_clear`].
pub fn mac_selinux_create_socket_prepare(label: &str) -> Result {
    if !selinux_init(false)? {
        return Ok(());
    }
    setsockcreatecon(Some(label)).or_else(|e| {
        log_selinux_enforcing_errno!(
            e,
            "Failed to set SELinux security context {label} for sockets"
        )
    })
}

pub fn mac_selinux_create_socket_clear() {
    if selinux_init(false) == Ok(true) {
        let _ = setsockcreatecon(None);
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
    let mut context_changed = false;
    if selinux_init(false) == Ok(true) && state().label_hnd.is_some() {
        mac_selinux_maybe_reload();
        let abspath = path_make_absolute_cwd(&path)?;
        match lookup_label(&abspath, libc::S_IFSOCK) {
            None | Some(Err(Errno::ENOENT)) => {}
            Some(Err(e)) => log_selinux_enforcing_errno!(
                e,
                "Failed to determine SELinux security context for {path}"
            )?,
            Some(Ok(fcon)) => match setfscreatecon(Some(&fcon)) {
                Ok(()) => context_changed = true,
                Err(e) => log_selinux_enforcing_errno!(
                    e,
                    "Failed to set SELinux security context {fcon} for {path}"
                )?,
            },
        }
    }
    let r = bind(fd, addr);
    if context_changed {
        let _ = setfscreatecon(None);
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
        // It is opened by its path later, which would follow links out of the root.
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
    mac_selinux_disable_logging();

    let chased = chaseat(AT_FDCWD, AT_FDCWD, root, ChaseFlags::MUST_BE_DIRECTORY)
        .map_err(|e| log_debug_errno!(e, "Failed to open root directory '{root}'"))?;
    let canonical_root = chased.path.clone();
    let rfd = chased.into_fd()?;
    let Some(policyroot) = get_selinux_policy_root(rfd.as_fd(), root)? else {
        return Ok(None);
    };

    let hnd = FileContexts::open(&policyroot).map_err(|e| {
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
        label_hnd: hnd,
        _rfd: rfd,
        root: canonical_root,
    }))
}

#[cfg(test)]
#[path = "tests/selinux_util.rs"]
mod tests;
