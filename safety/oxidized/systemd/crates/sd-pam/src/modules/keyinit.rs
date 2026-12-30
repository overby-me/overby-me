//! pam_keyinit: gives a login a session keyring of its own.
//!
//! The module in C is under the GPL. This was written from its manual page, pam_keyinit(8), from session-keyring(7), user-session-keyring(7) and
//! keyctl(2), and from `setup_keyring()` in upstream's `exec-invoke.c` (LGPL-2.1-or-later). Its source was not opened for this, and the messages
//! are ours.

use std::ffi::c_int;
use std::sync::{Mutex, PoisonError};

use nix::unistd::{getgid, getuid};
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::pam_util::*;
use sd_basic::user_util::Passwd;
use sd_basic::{Errno, Result as ErrnoResult};

use super::{Call, account};
use crate::dispatch::Choice;

const KEYCTL_GET_KEYRING_ID: libc::c_long = 0;
const KEYCTL_JOIN_SESSION_KEYRING: libc::c_long = 1;
const KEYCTL_REVOKE: libc::c_long = 3;
const KEYCTL_LINK: libc::c_long = 8;
const KEY_SPEC_SESSION_KEYRING: libc::c_long = -3;
const KEY_SPEC_USER_KEYRING: libc::c_long = -4;
const KEY_SPEC_USER_SESSION_KEYRING: libc::c_long = -5;

/// The keyring that we have made for this process, and whose it is. A process that forks to wait for the end of the session has it as well.
static MADE: Mutex<Option<(libc::c_long, libc::uid_t, libc::gid_t)>> = Mutex::new(None);

fn keyctl(cmd: libc::c_long, a: libc::c_long, b: libc::c_long) -> ErrnoResult<libc::c_long> {
    // SAFETY: none of these commands takes a pointer, except for the name in JOIN_SESSION_KEYRING, which is NULL.
    Errno::result(unsafe { libc::syscall(libc::SYS_keyctl, cmd, a, b) })
}

/// Calls `f` with these real IDs, by which the kernel decides whose keyrings are meant. The effective ones stay.
fn as_user<T>(
    uid: libc::uid_t,
    gid: libc::gid_t,
    f: impl FnOnce() -> ErrnoResult<T>,
) -> ErrnoResult<T> {
    const SAME: u32 = u32::MAX;
    let (old_uid, old_gid) = (getuid().as_raw(), getgid().as_raw());
    // SAFETY: plain system calls.
    let set_uid = |uid| Errno::result(unsafe { libc::setreuid(uid, SAME) }).map(drop);
    // SAFETY: as above.
    let set_gid = |gid| Errno::result(unsafe { libc::setregid(gid, SAME) }).map(drop);

    set_gid(gid)?;
    let r = set_uid(uid).and_then(|()| {
        let r = f();
        set_uid(old_uid)?;
        r
    });
    set_gid(old_gid)?;
    r
}

/// Whether the session has nothing but the keyring that all logins of the user share.
fn has_the_default() -> bool {
    let id = |keyring| keyctl(KEYCTL_GET_KEYRING_ID, keyring, 0);
    match (
        id(KEY_SPEC_SESSION_KEYRING),
        id(KEY_SPEC_USER_SESSION_KEYRING),
    ) {
        (Ok(session), Ok(default)) => session == default,
        (Err(_), _) => true,
        (Ok(_), Err(_)) => false,
    }
}

fn make(call: &Call, user: &Passwd) -> Result<(), c_int> {
    let made = as_user(user.uid, user.gid, || {
        let serial = keyctl(KEYCTL_JOIN_SESSION_KEYRING, 0, 0)?;
        keyctl(KEYCTL_LINK, KEY_SPEC_USER_KEYRING, KEY_SPEC_SESSION_KEYRING)?;
        Ok(serial)
    });
    match made {
        Ok(serial) => {
            *MADE.lock().unwrap_or_else(PoisonError::into_inner) =
                Some((serial, user.uid, user.gid));
            Ok(())
        }
        // A kernel without keyrings.
        Err(Errno::ENOSYS) => Err(PAM_IGNORE),
        Err(e) => {
            call.log(
                LOG_ERR,
                &format!("cannot make a session keyring for {}: {e}", user.name),
            );
            Err(PAM_SESSION_ERR)
        }
    }
}

pub(super) fn run(call: &Call) -> Result<(), c_int> {
    let (mut debug, mut force, mut revoke) = (false, false, false);
    for arg in call.args() {
        match arg.as_str() {
            "debug" => debug = true,
            "force" => force = true,
            "revoke" => revoke = true,
            // Nothing is said about it, as in C.
            _ => {}
        }
    }
    let made = *MADE.lock().unwrap_or_else(PoisonError::into_inner);
    let ends = match call.choice {
        Choice::Account => return Err(PAM_IGNORE),
        Choice::CloseSession => true,
        Choice::SetCred => call.flags & PAM_DELETE_CRED != 0,
        Choice::OpenSession => false,
    };

    if ends {
        let Some((serial, uid, gid)) = made.filter(|_| revoke) else {
            return Ok(());
        };
        *MADE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        // Somebody else may have done it, and the session is over in any case.
        if let Err(e) = as_user(uid, gid, || keyctl(KEYCTL_REVOKE, serial, 0)) {
            call.log(
                LOG_DEBUG,
                &format!("cannot revoke the session keyring: {e}"),
            );
        }
        return Ok(());
    }

    // Both the credentials and the session ask for one.
    if made.is_some() || !force && !has_the_default() {
        if debug {
            call.log(LOG_DEBUG, "there is a session keyring already");
        }
        return Ok(());
    }
    let user = call.user_or_log().map_err(|_e| PAM_SERVICE_ERR)?;
    let user = account(&user).ok_or(PAM_USER_UNKNOWN)?;
    make(call, &user)
}
