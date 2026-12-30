//! `pam_umask.c`: the umask from the configuration, and what the field GECOS of the user says about priority and limits.

use std::ffi::{c_int, c_long};

use sd_basic::Errno;
use sd_basic::log::{LOG_ERR, LOG_NOTICE};
use sd_basic::pam_util::*;
use sd_basic::user_util::{Passwd, getgrgid_malloc};

use super::{Call, account, strtol, strtoul};
use crate::dispatch::Choice;
use crate::handle::strerror;
use crate::modutil::search_key;

fn set_umask(mask: u64) -> libc::mode_t {
    // SAFETY: always succeeds.
    unsafe { libc::umask((mask & 0o777) as libc::mode_t) }
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// `setup_limits_from_gecos()`
fn apply_gecos(call: &Call, user: &Passwd, user_groups: bool, silent: bool) {
    if user_groups && user.uid != 0 && getgrgid_malloc(user.gid).is_ok_and(|g| g.name == user.name)
    {
        // Who has a group alone lets it do the same: 022 becomes 002.
        let old = set_umask(0o777);
        set_umask(u64::from((old & !0o70) | ((old >> 3) & 0o70)));
    }

    let complain = |message: &str| {
        if !silent {
            call.say(PAM_ERROR_MSG, &format!("{message}\n"));
        }
        call.log(LOG_ERR, message);
    };
    for field in user.gecos.split(',') {
        let (value, base, range) = if let Some(v) = strip_prefix_ignore_case(field, "umask=") {
            (v, 8, 0..=c_long::MAX)
        } else if let Some(v) = strip_prefix_ignore_case(field, "pri=") {
            (v, 10, c_long::from(c_int::MIN)..=c_long::from(c_int::MAX))
        } else if let Some(v) = strip_prefix_ignore_case(field, "ulimit=") {
            (v, 10, 0..=c_long::MAX / 512)
        } else {
            continue;
        };
        let (n, rest, fits) = strtol(value, base);
        // A number of no digits leaves everything.
        if rest.len() == value.len() || !rest.is_empty() || !fits || !range.contains(&n) {
            complain(&format!("invalid value in GECOS field: {field}"));
            continue;
        }
        if base == 8 {
            set_umask(n as u64);
        } else if *range.start() < 0 {
            Errno::clear();
            // SAFETY: a plain call. -1 can be the new priority, too.
            if unsafe { libc::nice(n as c_int) } == -1 && Errno::last() != Errno::from_raw(0) {
                complain(&format!("nice failed: {}", Errno::last().desc()));
            }
        } else {
            let limit = (n * 512) as libc::rlim_t;
            let limit = libc::rlimit {
                rlim_cur: limit,
                rlim_max: limit,
            };
            if let Err(e) = sd_basic::rlimit_util::setrlimit(libc::RLIMIT_FSIZE, &limit) {
                complain(&format!("setrlimit failed: {}", e.desc()));
            }
        }
    }
}

pub(super) fn run(call: &Call) -> Result<(), c_int> {
    if call.choice == Choice::CloseSession {
        return Ok(());
    }
    let (mut debug, mut user_groups, mut silent, mut umask) = (false, false, false, None);
    for arg in call.args() {
        if arg.is_empty() {
            continue;
        }
        match arg.to_ascii_lowercase().as_str() {
            "debug" => debug = true,
            "usergroups" => user_groups = true,
            "nousergroups" => user_groups = false,
            "silent" => silent = true,
            _ => match strip_prefix_ignore_case(&arg, "umask=") {
                Some(v) => umask = Some(v.to_owned()),
                None => call.log(LOG_ERR, &format!("Unknown option: `{arg}'")),
            },
        }
    }
    let umask = umask.or_else(|| {
        let v = search_key(c"/etc/login.defs", b"UMASK")
            .or_else(|| search_key(c"/etc/default/login", b"UMASK"))?;
        Some(String::from_utf8_lossy(&v).into_owned())
    });
    silent |= call.flags & PAM_SILENT != 0;

    let name = call.user().map_err(|r| {
        let message = format!("cannot determine user name: {}", strerror(r));
        call.log(LOG_NOTICE, &message);
        if r == PAM_CONV_AGAIN {
            PAM_INCOMPLETE
        } else {
            r
        }
    })?;
    let Some(user) = account(&name) else {
        call.log(LOG_NOTICE, &format!("account for {name} not found"));
        return Err(PAM_USER_UNKNOWN);
    };
    if let Some(umask) = umask {
        let (mask, rest, _) = strtoul(&umask, 8);
        if mask & 0o777 != 0 || rest.len() != umask.len() {
            set_umask(mask);
        }
    }
    apply_gecos(call, &user, user_groups, silent && !debug);
    Ok(())
}
