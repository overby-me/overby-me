//! pam_loginuid: tells the kernel who has logged in, for its audit messages.
//!
//! The module in C is under the GPL. This was written from its manual page, pam_loginuid(8), and from what the kernel says about
//! /proc/PID/loginuid and `AUDIT_GET`. Its source was not opened for this, and the messages are ours.

use std::ffi::c_int;
use std::fs;
use std::io::ErrorKind;

use sd_basic::libaudit_util::audit_daemon_is_running;
use sd_basic::log::LOG_ERR;
use sd_basic::pam_util::*;
use sd_basic::virt::running_in_userns;

use super::{Call, account};
use crate::dispatch::Choice;

const FILE: &str = "/proc/self/loginuid";

pub(super) fn run(call: &Call) -> Result<(), c_int> {
    // Nothing is said about others, as in C.
    let require_auditd = call.args().any(|arg| arg == "require_auditd");
    if call.choice != Choice::OpenSession {
        return Ok(());
    }

    let user = call.user_or_log().map_err(|_e| PAM_SESSION_ERR)?;
    let Some(user) = account(&user) else {
        call.log(LOG_ERR, &format!("there is no user {user}"));
        return Err(PAM_SESSION_ERR);
    };
    let r = set(call, user.uid);
    if require_auditd && !audit_daemon_is_running().unwrap_or(false) {
        call.log(LOG_ERR, "auditd is not running, which this service wants");
        return Err(PAM_SESSION_ERR);
    }
    r
}

fn set(call: &Call, uid: libc::uid_t) -> Result<(), c_int> {
    let current = match fs::read_to_string(FILE) {
        Ok(s) => s,
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(PAM_IGNORE),
        Err(e) => {
            call.log(LOG_ERR, &format!("cannot read {FILE}: {e}"));
            return Err(PAM_SESSION_ERR);
        }
    };
    // The kernel may refuse to set it twice, also to the same.
    if current.trim() == uid.to_string() {
        return Ok(());
    }
    fs::write(FILE, uid.to_string()).map_err(|e| {
        if running_in_userns().unwrap_or(false) {
            return PAM_IGNORE;
        }
        call.log(LOG_ERR, &format!("cannot write {uid} to {FILE}: {e}"));
        PAM_SESSION_ERR
    })
}
