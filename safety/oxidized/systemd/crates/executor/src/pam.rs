//! The PAM session of a service, from `src/core/exec-invoke.c`.

use std::ffi::{CStr, CString};
use std::ptr;

use nix::sys::signal::{SigSet, Signal};
use nix::unistd::getppid;

use sd_basic::ask_password_api::{AskPasswordFlags, AskPasswordRequest, ask_password_auto};
use sd_basic::barrier::{Barrier, BarrierRole};
use sd_basic::exit_status::{EXIT_PAM, EXIT_SUCCESS};
use sd_basic::fd_util::safe_close;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, log_get_max_level};
use sd_basic::memory_util::Erased;
use sd_basic::pam_util::*;
use sd_basic::path_util::{path_join, path_startswith};
use sd_basic::process_util::{ForkFlags, ForkResult, getpid_cached, pidref_safe_fork, prctl_safe};
use sd_basic::signal_util::{ignore_signals, sigprocmask, sigprocmask_many};
use sd_basic::terminal_util::{getttyname_malloc, resolve_dev_console, tty_is_console};
use sd_basic::time::{USEC_PER_SEC, now};
use sd_basic::user_util::fully_set_uid_gid;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_info,
    log_warning_errno,
};
use systemd_core::cgroup::CGroupContext;
use systemd_core::exec_credential::exec_context_get_credential_directory;
use systemd_core::execute::{
    ExecContext, ExecParameters, exec_context_tty_path, exec_needs_cgroup_namespace,
};

use crate::exec_invoke::{STDIN, attach_to_subcgroup, closelog, fd, set_env};

/// What the conversation function has to know.
struct ConvData<'a> {
    context: &'a ExecContext,
    params: &'a ExecParameters,
}

/// The answer, with a NUL byte at the end.
fn ask(data: &ConvData, message: Option<&str>, echo: bool) -> Result<Erased> {
    let pam_name = data.context.pam_name.as_deref().unwrap_or_default();
    let request = AskPasswordRequest {
        message,
        credential: Some(&format!("pam.authtok.{pam_name}")),
        until: now(libc::CLOCK_MONOTONIC).saturating_add(15 * USEC_PER_SEC),
        ..Default::default()
    };
    let mut flags = AskPasswordFlags::ACCEPT_CACHED | AskPasswordFlags::NO_TTY;
    if echo {
        flags |= AskPasswordFlags::ECHO;
    }
    let acquired = ask_password_auto(&request, flags)
        .map_err(|e| log_error_errno!(e, "Failed to query for password"))?;
    let mut answer = acquired.first().ok_or(Errno::ENOKEY)?.as_bytes().to_vec();
    answer.push(0);
    Ok(Erased::from(answer))
}

/// One answer per message, `None` for those that do not ask.
fn converse(
    data: &ConvData,
    messages: &[PamMessage],
) -> std::result::Result<Vec<Option<Erased>>, i32> {
    let mut set_credential_env_var = false;
    let mut answers = Vec::new();
    for m in messages {
        let text = if m.msg.is_null() {
            None
        } else {
            // SAFETY: a message has a string, or none.
            Some(unsafe { CStr::from_ptr(m.msg) }.to_string_lossy())
        };
        let shown = text.as_deref().unwrap_or_default();
        answers.push(match m.msg_style {
            PAM_PROMPT_ECHO_ON | PAM_PROMPT_ECHO_OFF => {
                // The answer can be in a credential of the service.
                if !set_credential_env_var {
                    let unit_id = data.params.unit_id.as_deref().unwrap_or_default();
                    let dir =
                        exec_context_get_credential_directory(data.context, data.params, unit_id);
                    set_env("CREDENTIALS_DIRECTORY", dir.ok().flatten().as_deref());
                    set_credential_env_var = true;
                }
                let echo = m.msg_style == PAM_PROMPT_ECHO_ON;
                Some(ask(data, text.as_deref(), echo).map_err(|_e| PAM_CONV_ERR)?)
            }
            PAM_ERROR_MSG => {
                log_error!("PAM: {shown}");
                None
            }
            PAM_TEXT_INFO => {
                log_info!("PAM: {shown}");
                None
            }
            _ => return Err(PAM_CONV_ERR),
        });
    }
    Ok(answers)
}

unsafe extern "C" fn ask_password_conv(
    num_msg: libc::c_int,
    msg: *const *const PamMessage,
    ret: *mut *mut PamResponse,
    userdata: *mut libc::c_void,
) -> libc::c_int {
    let Ok(n) = usize::try_from(num_msg) else {
        return PAM_CONV_ERR;
    };
    // SAFETY: PamSession::start() was given this data, which outlives the session.
    let data = unsafe { &*userdata.cast::<ConvData>() };
    // SAFETY: libpam passes a pointer to a pointer.
    let first = unsafe { msg.read() };
    let messages = if n == 0 {
        &[]
    } else {
        // SAFETY: Linux-PAM has the messages in one array, as upstream relies on, too.
        unsafe { std::slice::from_raw_parts(first, n) }
    };
    let answers = match converse(data, messages) {
        Ok(answers) => answers,
        Err(code) => return code,
    };

    // SAFETY: plain allocation. All zeroes means that there are no answers.
    let array = unsafe { libc::calloc(n.max(1), size_of::<PamResponse>()) }.cast::<PamResponse>();
    if array.is_null() {
        return PAM_BUF_ERR;
    }
    // SAFETY: just allocated in that size, and nobody else knows it yet.
    let responses = unsafe { std::slice::from_raw_parts_mut(array, n) };
    for (response, answer) in responses.iter_mut().zip(&answers) {
        if let Some(answer) = answer {
            // SAFETY: ask() has put a NUL byte at the end.
            response.resp = unsafe { libc::strdup(answer.as_ptr().cast()) };
        }
    }
    // SAFETY: libpam wants the result there, and frees it.
    unsafe { ret.write(array) };
    PAM_SUCCESS
}

/// A transaction with libpam. It is not ended when this is dropped: there is a copy in the child
/// that closes the session, and only one of both must end it.
struct PamSession {
    pam: &'static LibPam,
    /// From a successful pam_start(), and not passed to pam_end() yet.
    handle: *mut PamHandle,
}

/// An error code of PAM that is not `PAM_SUCCESS`.
struct PamError(i32);

fn check(code: i32) -> std::result::Result<(), PamError> {
    if code == PAM_SUCCESS {
        Ok(())
    } else {
        Err(PamError(code))
    }
}

impl PamSession {
    /// # Safety
    ///
    /// What the conversation function gets has to be valid as long as modules can call it.
    unsafe fn start(
        pam: &'static LibPam,
        service: &CStr,
        user: &CStr,
        conv: &PamConv,
    ) -> std::result::Result<Self, PamError> {
        let mut handle = ptr::null_mut();
        // SAFETY: libpam copies the strings and the structure.
        let code =
            unsafe { (pam.pam_start)(service.as_ptr(), user.as_ptr(), conv, &raw mut handle) };
        check(code)?;
        Ok(Self { pam, handle })
    }

    fn set_tty(&self, tty: &CStr) -> std::result::Result<(), PamError> {
        // SAFETY: the handle is valid, and the item a string, which is copied.
        check(unsafe { (self.pam.pam_set_item)(self.handle, PAM_TTY, tty.as_ptr().cast()) })
    }

    fn putenv(&self, assignment: &CStr) -> std::result::Result<(), PamError> {
        // SAFETY: the handle is valid, and the string is copied.
        check(unsafe { (self.pam.pam_putenv)(self.handle, assignment.as_ptr()) })
    }

    fn acct_mgmt(&self, flags: i32) -> std::result::Result<(), PamError> {
        // SAFETY: the handle is valid.
        check(unsafe { (self.pam.pam_acct_mgmt)(self.handle, flags) })
    }

    fn setcred(&self, flags: i32) -> std::result::Result<(), PamError> {
        // SAFETY: the handle is valid.
        check(unsafe { (self.pam.pam_setcred)(self.handle, flags) })
    }

    fn open_session(&self, flags: i32) -> std::result::Result<(), PamError> {
        // SAFETY: the handle is valid.
        check(unsafe { (self.pam.pam_open_session)(self.handle, flags) })
    }

    fn close_session(&self, flags: i32) -> std::result::Result<(), PamError> {
        // SAFETY: the handle is valid.
        check(unsafe { (self.pam.pam_close_session)(self.handle, flags) })
    }

    /// The environment that the modules want.
    fn getenvlist(&self) -> std::result::Result<Vec<String>, PamError> {
        // SAFETY: the handle is valid.
        let list = unsafe { (self.pam.pam_getenvlist)(self.handle) };
        if list.is_null() {
            return Err(PamError(PAM_BUF_ERR));
        }
        let mut env = Vec::new();
        for i in 0.. {
            // SAFETY: the list ends with a null pointer, which was not reached yet.
            let entry = unsafe { list.add(i) };
            // SAFETY: as above.
            let string = unsafe { entry.read() };
            if string.is_null() {
                break;
            }
            // SAFETY: the other entries are strings.
            let text = unsafe { CStr::from_ptr(string) };
            env.push(text.to_string_lossy().into_owned());
            // SAFETY: the caller of pam_getenvlist() has to free them.
            unsafe { libc::free(string.cast()) };
        }
        // SAFETY: as above, the list itself.
        unsafe { libc::free(list.cast()) };
        Ok(env)
    }

    fn log(&self, level: i32, error: &PamError, message: &str) {
        // SAFETY: the handle is valid.
        unsafe { pam_syslog_pam_error(self.pam, self.handle, level, error.0, message) };
    }

    fn close_and_delete_credentials(&self, flags: i32) -> std::result::Result<(), PamError> {
        let r = self.close_session(flags);
        if let Err(e) = &r {
            self.log(LOG_DEBUG, e, "pam_close_session() failed: @PAMERR@");
        }
        let s = self.setcred(PAM_DELETE_CRED | flags);
        if let Err(e) = &s {
            self.log(
                LOG_DEBUG,
                e,
                "pam_setcred(PAM_DELETE_CRED) failed: @PAMERR@",
            );
        }
        r.and(s)
    }

    /// The status tells the modules how it went.
    fn end(self, status: i32) {
        // SAFETY: the handle is valid, and not used after this.
        unsafe { (self.pam.pam_end)(self.handle, status) };
    }
}

fn exec_context_get_tty_for_pam(context: &ExecContext) -> Option<String> {
    // Standard input may be a terminal already.
    if let Ok(tty) = getttyname_malloc(fd(STDIN)) {
        let q = path_join(&["/dev/", &tty]);
        log_debug!("Got TTY '{q}' from STDIN.");
        return Some(q);
    }

    // exec_context_tty_path() has a default, which is not meant here.
    if context.tty_path.is_none() && !context.std_input.is_terminal() {
        return None;
    }
    let t = exec_context_tty_path(context)?;
    if tty_is_console(t) {
        return match resolve_dev_console() {
            Err(e) => {
                log_debug_errno!(e, "Failed to resolve /dev/console, ignoring");
                None
            }
            Ok(tty) => {
                log_debug!("Got TTY '{tty}' from /dev/console.");
                Some(tty)
            }
        };
    }
    let tty = if path_startswith(t, "/dev/").is_some() {
        t.to_owned()
    } else {
        path_join(&["/dev/", t])
    };
    log_debug!("Got TTY '{tty}' from TTYPath= setting.");
    Some(tty)
}

enum Failure {
    Pam(PamError),
    Errno(Errno),
}

impl From<PamError> for Failure {
    fn from(e: PamError) -> Self {
        Self::Pam(e)
    }
}

impl From<Errno> for Failure {
    fn from(e: Errno) -> Self {
        Self::Errno(e)
    }
}

fn c_string(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_e| Errno::EINVAL)
}

/// Whose session it is, and what for.
pub struct PamSetup<'a> {
    pub context: &'a ExecContext,
    pub cgroup_context: &'a CGroupContext,
    pub params: &'a ExecParameters,
    pub user: &'a str,
    pub uid: u32,
    pub gid: u32,
    pub needs_sandboxing: bool,
}

impl PamSetup<'_> {
    /// Opens the session, and returns the environment that it wants. `close_session` tells whether
    /// it has to be closed after a failure.
    fn open(
        &self,
        session: &PamSession,
        env: &[String],
        flags: i32,
        close_session: &mut bool,
    ) -> std::result::Result<Vec<String>, Failure> {
        if let Some(tty) = exec_context_get_tty_for_pam(self.context) {
            session.set_tty(&c_string(&tty)?)?;
        }
        for nv in env {
            session.putenv(&c_string(nv)?)?;
        }
        session.acct_mgmt(flags)?;
        if let Err(e) = session.setcred(PAM_ESTABLISH_CRED | flags) {
            let message = "pam_setcred(PAM_ESTABLISH_CRED) failed, ignoring: @PAMERR@";
            session.log(LOG_DEBUG, &e, message);
        }
        session.open_session(flags)?;
        *close_session = true;
        Ok(session.getenvlist()?)
    }

    /// The child's job: to close the session when the service is gone.
    fn child(
        &self,
        session: PamSession,
        mut barrier: Barrier,
        parent: nix::unistd::Pid,
        flags: i32,
    ) -> i32 {
        if self.needs_sandboxing
            && exec_needs_cgroup_namespace(self.context)
            && let Some(cgroup_path) = &self.params.cgroup_path
            // The main process moves there only after it has its cgroup namespace.
            && attach_to_subcgroup(self.cgroup_context, self.params, cgroup_path).is_err()
        {
            return EXIT_PAM;
        }

        barrier.set_role(BarrierRole::Child);

        for raw in &self.params.fds {
            safe_close(*raw);
        }
        // The manager waits for the other end to be closed by execve().
        if let Some(exec_fd) = self.params.exec_fd {
            safe_close(exec_fd);
        }

        // Without privileges the parent is allowed to kill us when it dies.
        if let Err(e) = fully_set_uid_gid(self.uid, self.gid, &[]) {
            log_warning_errno!(e, "Failed to drop privileges in sd-pam");
        }
        let _ = ignore_signals(&[libc::SIGPIPE]);

        let mut ret = EXIT_PAM;
        let mut closed = Ok(());
        if prctl_safe(libc::PR_SET_PDEATHSIG, libc::SIGTERM as u64, 0, 0, 0).is_ok() {
            barrier.place();
            if getppid() == parent {
                let mut ss = SigSet::empty();
                ss.add(Signal::SIGTERM);
                let _ = ss.wait();
            }
            // Else we were told to go away while the service is still there.
            if getppid() != parent {
                closed = session.close_and_delete_credentials(flags);
            }
            if closed.is_ok() {
                ret = EXIT_SUCCESS;
            }
        }
        // Modules treat a forked child differently, see pam_end(3).
        session.end(closed.err().map_or(PAM_SUCCESS, |e| e.0) | flags | PAM_DATA_SILENT);
        ret
    }

    fn fork_child(
        &self,
        session: &mut Option<PamSession>,
        mut barrier: Barrier,
        flags: i32,
    ) -> Result {
        // The child waits for SIGTERM, and must not miss it.
        let old_ss = sigprocmask_many(libc::SIG_BLOCK, &[libc::SIGTERM])?;
        let parent = nix::unistd::Pid::from_raw(getpid_cached());

        if let ForkResult::Child(_) = pidref_safe_fork("(sd-pam)", ForkFlags::empty())? {
            let status = match session.take() {
                Some(session) => self.child(session, barrier, parent, flags),
                None => EXIT_PAM,
            };
            // SAFETY: always succeeds. A forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(status) };
        }

        barrier.set_role(BarrierRole::Parent);
        // The child does the rest.
        *session = None;
        sigprocmask(libc::SIG_SETMASK, Some(&old_ss))?;

        // The modules may have opened it.
        closelog();

        if !barrier.place_and_sync() {
            log_error!("PAM initialization failed");
        }
        Ok(())
    }

    /// `setup_pam()`: opens the session in this process, which becomes the service. A child stays
    /// behind until this process is gone, and closes the session then.
    pub fn run(&self, env: &mut Vec<String>) -> Result {
        let pam = dlopen_libpam(LOG_ERR)?;
        let flags = if log_get_max_level() < LOG_DEBUG {
            PAM_SILENT
        } else {
            0
        };

        let data = ConvData {
            context: self.context,
            params: self.params,
        };
        let conv = PamConv {
            conv: ask_password_conv,
            appdata_ptr: (&raw const data).cast_mut().cast(),
        };

        let mut session = None;
        let mut close_session = false;
        let r = (|| -> std::result::Result<Vec<String>, Failure> {
            let barrier = Barrier::new()?;
            let service = c_string(self.context.pam_name.as_deref().unwrap_or_default())?;
            // SAFETY: the data lives until the end of this function, and modules can only ask for
            // something in calls made from here, or by the child in its copy of it.
            let started =
                unsafe { PamSession::start(pam, &service, &c_string(self.user)?, &conv) }?;
            let started = session.insert(started);
            let e = self.open(started, env, flags, &mut close_session)?;
            self.fork_child(&mut session, barrier, flags)?;
            Ok(e)
        })();

        let failure = match r {
            Ok(e) => {
                *env = e;
                return Ok(());
            }
            Err(failure) => failure,
        };
        let (error, mut status) = match failure {
            // These do not map to an errno.
            Failure::Pam(e) => {
                let message = "PAM failed: @PAMERR@";
                match &session {
                    Some(session) => session.log(LOG_ERR, &e, message),
                    None => {
                        // SAFETY: libpam accepts a null pointer in place of a handle here.
                        unsafe {
                            pam_syslog_pam_error(pam, ptr::null_mut(), LOG_ERR, e.0, message)
                        };
                    }
                }
                (Errno::EPERM, e.0)
            }
            Failure::Errno(e) => (log_error_errno!(e, "PAM failed"), PAM_SUCCESS),
        };
        if let Some(session) = session {
            if close_session {
                let closed = session.close_and_delete_credentials(flags);
                status = closed.err().map_or(PAM_SUCCESS, |e| e.0);
            }
            session.end(status | flags);
        }
        closelog();
        Err(error)
    }
}

#[cfg(test)]
#[path = "tests/pam.rs"]
mod tests;
