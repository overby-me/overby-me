//! Runs the modules of a stack, from `pam_dispatch.c` and `pam_audit.c`.

use std::ffi::{CStr, c_int};
use std::os::fd::AsFd;
use std::rc::Rc;

use sd_basic::Errno;
use sd_basic::libaudit_util::{AccountMessage, audit_log_account, audit_open};
use sd_basic::log::{LOG_CRIT, LOG_ERR};
use sd_basic::pam_util::*;

use crate::config::{Action, Entry, HandlerType, MAX_LEVEL, RETURN_VALUES, Services};
use crate::handle::{Current, Handle};

/// What a broken entry returns.
const MUST_FAIL_CODE: c_int = PAM_PERM_DENIED;

const AUDIT_USER_ACCT: i32 = 1101;
const AUDIT_CRED_ACQ: i32 = 1103;
const AUDIT_CRED_DISP: i32 = 1104;
const AUDIT_USER_START: i32 = 1105;
const AUDIT_USER_END: i32 = 1106;
const AUDIT_USER_ERR: i32 = 1109;
const AUDIT_CRED_REFR: i32 = 1110;

/// Which function of the modules is called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    SetCred,
    Account,
    OpenSession,
    CloseSession,
}

impl Choice {
    pub(crate) fn symbol(self) -> &'static CStr {
        match self {
            Self::SetCred => c"pam_sm_setcred",
            Self::Account => c"pam_sm_acct_mgmt",
            Self::OpenSession => c"pam_sm_open_session",
            Self::CloseSession => c"pam_sm_close_session",
        }
    }

    /// `_pam_choice2str()`
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::SetCred => "setcred",
            Self::Account => "account",
            Self::OpenSession | Self::CloseSession => "session",
        }
    }

    fn entries(self, services: &Services) -> &[Rc<Entry>] {
        let [conf, other] = [&services.conf, &services.other].map(|s| match self {
            Self::SetCred => &s.auth,
            Self::Account => &s.account,
            Self::OpenSession | Self::CloseSession => &s.session,
        });
        if conf.is_empty() { other } else { conf }
    }
}

/// What the modules before have made of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Impression {
    Undefined,
    Positive,
    Negative,
}

#[derive(Clone, Copy)]
struct State {
    impression: Impression,
    status: c_int,
}

impl State {
    const UNDEFINED: Self = Self {
        impression: Impression::Undefined,
        status: MUST_FAIL_CODE,
    };

    /// A module is content, or at least nobody else has complained yet.
    fn improve(&mut self, retval: c_int, cached: c_int) {
        let open = self.impression == Impression::Undefined
            || (self.impression == Impression::Positive && self.status == PAM_SUCCESS);
        // `PAM_IGNORE` can only come from closing a session whose opening was not ignored.
        if open && (retval != PAM_IGNORE || cached == retval) {
            self.impression = Impression::Positive;
            self.status = retval;
        }
    }
}

/// Where a stack has stopped because a module waits for something.
pub(crate) struct Former {
    choice: Choice,
    depth: usize,
    state: State,
    substacks: [State; MAX_LEVEL],
    grantors: Vec<bool>,
}

/// `_pam_dispatch_aux()`
fn run(
    handle: &Handle,
    flags: c_int,
    choice: Choice,
    entries: &[Rc<Entry>],
    former: Option<Former>,
    grantors: &mut Vec<bool>,
) -> c_int {
    if entries.is_empty() {
        let service = String::from_utf8_lossy(&handle.service_name()).into_owned();
        handle.log(
            LOG_ERR,
            &format!("no modules loaded for `{service}' service"),
        );
        return MUST_FAIL_CODE;
    }

    let mut state = State::UNDEFINED;
    let mut substacks = [State::UNDEFINED; MAX_LEVEL];
    let mut depth = 0;
    if let Some(f) = former {
        (state, substacks, depth) = (f.state, f.substacks, f.depth);
        *grantors = f.grantors;
    }
    grantors.resize(entries.len(), false);

    let mut previous_level = match depth {
        0 => 0,
        d => entries[d - 1].level,
    };
    while let Some(entry) = entries.get(depth) {
        let level = entry.level;
        // The stack that a line belongs to ends before the first one with a lower level.
        let next_of_stack = |depth: usize| entries.get(depth + 1).filter(|e| e.level >= level);

        if previous_level < level {
            substacks[level] = state;
        }
        previous_level = level;

        let mut retval = match entry.handler {
            HandlerType::MustFail => MUST_FAIL_CODE,
            HandlerType::Substack => {
                depth += 1;
                continue;
            }
            HandlerType::Module | HandlerType::SilentModule => {
                handle.set_current(Some(Current {
                    entry: Rc::clone(entry),
                    choice,
                }));
                let r = entry
                    .module
                    .as_ref()
                    .and_then(|m| m.call(handle, choice, flags, &entry.args));
                handle.set_current(None);
                r.unwrap_or(PAM_MODULE_UNKNOWN)
            }
        };
        if retval == PAM_INCOMPLETE {
            handle.stop(Former {
                choice,
                depth,
                state,
                substacks,
                grantors: std::mem::take(grantors),
            });
            return retval;
        }

        // A session is closed by the modules that were run to open it, even if they return something else now.
        let cached = if choice == Choice::CloseSession {
            // -1 is `_PAM_INVALID_RETVAL`.
            entry.cached.get().filter(|c| *c != -1).unwrap_or(retval)
        } else {
            if choice != Choice::SetCred {
                entry.cached.set(Some(retval));
            }
            retval
        };
        let action = usize::try_from(cached)
            .ok()
            .filter(|c| *c < RETURN_VALUES)
            .and_then(|c| entry.actions[c]);
        let action = action.unwrap_or_else(|| {
            retval = MUST_FAIL_CODE;
            Action::Bad
        });

        let mut decided = false;
        match action {
            Action::Ignore => {}
            Action::Reset => state = substacks[level],
            Action::Ok | Action::Done => {
                state.improve(retval, cached);
                if state.impression == Impression::Positive {
                    if retval == PAM_SUCCESS {
                        grantors[depth] = true;
                    }
                    decided = action == Action::Done;
                }
            }
            Action::Bad | Action::Die => {
                if state.impression != Impression::Negative {
                    state.impression = Impression::Negative;
                    state.status = if retval == PAM_IGNORE {
                        MUST_FAIL_CODE
                    } else {
                        retval
                    };
                }
                decided = action == Action::Die;
            }
            Action::Jump(mut n) => {
                // For these two it was another call that decided about the jump. Now the module counts as if it was required, too.
                if matches!(choice, Choice::SetCred | Choice::CloseSession) {
                    if state.impression == Impression::Undefined && retval == PAM_SUCCESS {
                        grantors[depth] = true;
                    }
                    state.improve(retval, cached);
                }
                while n > 0 && next_of_stack(depth).is_some() {
                    depth += 1;
                    // A substack is one module.
                    while entries.get(depth + 1).is_some_and(|e| e.level > level) {
                        depth += 1;
                    }
                    n -= 1;
                }
                if n > 0 {
                    handle.log(LOG_ERR, "bad jump in stack");
                    state = State {
                        impression: Impression::Negative,
                        status: MUST_FAIL_CODE,
                    };
                }
            }
        }
        if decided {
            while next_of_stack(depth).is_some() {
                depth += 1;
            }
        }
        depth += 1;
    }

    if state.status == PAM_SUCCESS && state.impression != Impression::Positive {
        return MUST_FAIL_CODE;
    }
    state.status
}

/// `_pam_dispatch()`: from here on a module can do what the program cannot.
pub(crate) fn dispatch(handle: &Handle, flags: c_int, choice: Choice) -> c_int {
    let mut grantors = Vec::new();
    let mut names = Vec::new();
    let retval = match handle.services() {
        Err(e) => {
            handle.log(LOG_ERR, "unable to dispatch function");
            e
        }
        Ok(services) => {
            let entries = choice.entries(&services);
            let former = handle.resume();
            if let Some(f) = former.as_ref().filter(|f| f.choice != choice) {
                let message = format!(
                    "application failed to re-exec stack [{:?}:{choice:?}]",
                    f.choice
                );
                handle.log(LOG_ERR, &message);
                handle.set_former(former);
                PAM_ABORT
            } else {
                handle.set_from_module(true);
                let r = run(handle, flags, choice, entries, former, &mut grantors);
                handle.set_from_module(false);
                names = entries
                    .iter()
                    .zip(&grantors)
                    .filter(|(_, g)| **g)
                    .map(|(e, _)| e.name.to_string_lossy().into_owned())
                    .collect();
                r
            }
        }
    };
    log_choice(handle, choice, retval, flags, &names)
}

/// `_pam_auditlog()`: whoever cannot be recorded does not get in.
fn log_choice(
    handle: &Handle,
    choice: Choice,
    retval: c_int,
    flags: c_int,
    grantors: &[String],
) -> c_int {
    let (operation, kind) = match choice {
        Choice::OpenSession => ("session_open", AUDIT_USER_START),
        Choice::CloseSession => ("session_close", AUDIT_USER_END),
        Choice::Account => ("accounting", AUDIT_USER_ACCT),
        Choice::SetCred => (
            "setcred",
            if flags & PAM_ESTABLISH_CRED != 0 {
                AUDIT_CRED_ACQ
            } else if flags & (PAM_REINITIALIZE_CRED | PAM_REFRESH_CRED) != 0 {
                AUDIT_CRED_REFR
            } else if flags & PAM_DELETE_CRED != 0 {
                AUDIT_CRED_DISP
            } else {
                AUDIT_USER_ERR
            },
        ),
    };
    let granted = if retval == PAM_SUCCESS && !grantors.is_empty() {
        grantors.join(",")
    } else {
        "?".to_owned()
    };
    let message = format!("PAM:{operation} grantors={granted}");
    write_audit(handle, kind, &message, retval).unwrap_or_else(|e| e.unwrap_or(retval))
}

/// `_pam_audit_end()`: the transaction ends, and no stack was run.
pub(crate) fn log_end(handle: &Handle) {
    if !handle.is_audited() {
        let _ = write_audit(
            handle,
            AUDIT_USER_ERR,
            "PAM:bad_ident grantors=?",
            PAM_USER_UNKNOWN,
        );
    }
}

/// Returns what the caller has to return: `retval`, or an error. `Err(None)` if the kernel has no audit.
pub(crate) fn write_audit(
    handle: &Handle,
    kind: c_int,
    message: &str,
    retval: c_int,
) -> Result<c_int, Option<c_int>> {
    let fd = audit_open().map_err(|e| {
        if matches!(
            e,
            Errno::EINVAL | Errno::EPROTONOSUPPORT | Errno::EAFNOSUPPORT
        ) {
            return None;
        }
        // Only if the system is short of something. Then nobody may log in without a trace.
        handle.log(LOG_CRIT, &format!("audit_open() failed: {}", e.desc()));
        Some(PAM_SYSTEM_ERR)
    })?;
    let text = |item| handle.item_text(item);
    let user = text(PAM_USER).filter(|_| retval != PAM_USER_UNKNOWN);
    let m = AccountMessage {
        operation: message,
        name: user.as_deref().unwrap_or("?"),
        host: text(PAM_RHOST),
        tty: text(PAM_TTY),
        success: retval == PAM_SUCCESS,
    };
    let r = audit_log_account(fd.as_fd(), kind, &m);
    handle.set_audited();
    match r {
        Ok(()) | Err(Errno::EPERM) => Ok(retval),
        Err(e) => {
            handle.log_audit_error(e);
            Err(Some(PAM_SYSTEM_ERR))
        }
    }
}
