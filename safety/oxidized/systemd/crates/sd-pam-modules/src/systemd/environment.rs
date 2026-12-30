//! The environment and the limits of the processes of a session.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use libc::{gid_t, uid_t};
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, fchmod, fstat};
use nix::unistd::{AccessFlags, Gid, Uid, UnlinkatFlags, access, fchown, unlinkat};
use sd_basic::capability_util::{
    cap_test_all, capability_ambient_set_apply, capability_bounding_set_drop,
};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::creds_util::read_credential;
use sd_basic::fs_util::{open_mkdir_at, rename_noreplace};
use sd_basic::locale_util::locale_is_installed;
use sd_basic::log::{LOG_ERR, LOG_WARNING};
use sd_basic::parse_util::nice_is_valid;
use sd_basic::path_util::path_join;
use sd_basic::rlimit_util::{rlimit_to_string, setrlimit_closest};
use sd_basic::time::timezone_is_valid;
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::{Errno, Result};
use sd_userdb::user_record::MODE_INVALID;
use sd_userdb::{UserDisposition, UserRecord};

use crate::systemd::context::SessionContext;
use crate::systemd::{CAP_MASK_UNSET, PamResult, Session};

const CAP_WAKE_ALARM: u32 = 35;

pub fn import_shell_credentials(s: &Session) -> PamResult {
    for (credential, varname) in [
        ("shell.prompt.prefix", "SHELL_PROMPT_PREFIX"),
        ("shell.prompt.suffix", "SHELL_PROMPT_SUFFIX"),
        ("shell.welcome", "SHELL_WELCOME"),
    ] {
        match read_credential(credential) {
            Ok(value) => s.putenv_assign(varname, &String::from_utf8_lossy(&value))?,
            Err(e) => s.debug_errno(
                e,
                &format!("Failed to read credential '{credential}', ignoring: %m"),
            ),
        }
    }
    Ok(())
}

fn putenv_and_log(s: &Session, e: &str) -> PamResult {
    s.pam.putenv(e).map_err(|r| {
        s.pam.syslog_pam_error(
            LOG_ERR,
            r,
            &format!("Failed to set PAM environment variable {e}: @PAMERR@"),
        )
    })?;
    s.debug(&format!(
        "PAM environment variable {e} set based on user record."
    ));
    Ok(())
}

/// Users who are physically there and services of users may wake up the machine, for alarm clocks.
fn pick_default_capability_ambient_set(
    ur: &UserRecord,
    service: Option<&str>,
    seat: Option<&str>,
) -> u64 {
    let present = service == Some("systemd-user") || seat.is_some_and(|s| !s.is_empty());
    if ur.disposition() == Some(UserDisposition::Regular) && present {
        1 << CAP_WAKE_ALARM
    } else {
        CAP_MASK_UNSET
    }
}

pub fn apply_user_record_settings(
    s: &Session,
    ur: &UserRecord,
    c: &SessionContext,
    default_capability_bounding_set: u64,
    default_capability_ambient_set: u64,
) -> PamResult {
    if ur.umask != MODE_INVALID {
        // SAFETY: only sets the mask.
        unsafe { libc::umask(ur.umask) };
        s.debug(&format!(
            "Set user umask to {:04o} based on user record.",
            ur.umask
        ));
    }
    for e in &ur.environment {
        putenv_and_log(s, e)?;
    }
    if let Some(email) = &ur.email_address {
        putenv_and_log(s, &format!("EMAIL={email}"))?;
    }
    if let Some(tz) = &ur.time_zone {
        if timezone_is_valid(tz) {
            putenv_and_log(s, &format!("TZ=:{tz}"))?;
        } else {
            s.debug("Time zone specified in user record is not valid locally, not setting $TZ.");
        }
    }

    let langs = ur.languages();
    if let Some(first) = langs.first() {
        if locale_is_installed(first) == Ok(true) {
            putenv_and_log(s, &format!("LANG={first}"))?;
            if langs.len() > 1 {
                putenv_and_log(s, &format!("LANGUAGE={}", langs.join(":")))?;
            }
        } else {
            s.debug(
                "Preferred languages specified in user record are not installed locally, not setting $LANG or \
                 $LANGUAGE.",
            );
        }
    }

    if nice_is_valid(ur.nice_level) {
        // SAFETY: only changes our priority.
        if unsafe { libc::nice(ur.nice_level) } < 0 {
            let message = format!(
                "Failed to set nice level to {}, ignoring: %m",
                ur.nice_level
            );
            s.pam.syslog_errno(LOG_WARNING, Errno::last(), &message);
        } else {
            s.debug(&format!(
                "Nice level set to {}, based on user record.",
                ur.nice_level
            ));
        }
    }

    for (rl, limit) in (0u32..).zip(&ur.rlimits) {
        let Some(limit) = limit else { continue };
        let name = rlimit_to_string(rl).unwrap_or_default();
        match setrlimit_closest(rl, limit) {
            Ok(()) => s.debug(&format!("Resource limit {name} set, based on user record.")),
            Err(e) => {
                s.error_errno(
                    e,
                    &format!("Failed to set resource limit {name}, ignoring: %m"),
                );
            }
        }
    }

    let or = |set, default| if set == CAP_MASK_UNSET { default } else { set };
    let ambient_default = or(
        default_capability_ambient_set,
        pick_default_capability_ambient_set(ur, c.service.as_deref(), c.seat.as_deref()),
    );
    let a = or(ur.capability_ambient_set(), ambient_default);
    let b = or(
        ur.capability_bounding_set(),
        default_capability_bounding_set,
    );
    if a != CAP_MASK_UNSET
        && a != 0
        && let Err(e) = capability_ambient_set_apply(a & b, true)
    {
        s.error_errno(e, "Failed to set ambient capabilities, ignoring: %m");
    }
    if b != CAP_MASK_UNSET
        && !cap_test_all(b)
        && let Err(e) = capability_bounding_set_drop(b, false)
    {
        s.error_errno(e, "Failed to set bounding capabilities, ignoring: %m");
    }
    Ok(())
}

/// The new directory gets its owner and mode under another name, so that nobody ever sees it without them.
fn mkdir_chown_open_directory(
    parent: BorrowedFd,
    name: &str,
    uid: uid_t,
    gid: gid_t,
    mode: u32,
) -> Result<OwnedFd> {
    let remove = |t: &str| {
        let _ = unlinkat(parent, t, UnlinkatFlags::RemoveDir);
    };
    let mut attempt = 0;
    loop {
        match openat(
            parent,
            name,
            OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW,
            Mode::empty(),
        ) {
            Err(Errno::ENOENT) => (),
            r => return r,
        }
        let t = tempfn_random(name, None)?;
        let fd = open_mkdir_at(parent, &t, OFlag::O_CLOEXEC | OFlag::O_EXCL, 0o700)?;
        fchown(&fd, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)))
            .and_then(|()| fchmod(&fd, Mode::from_bits_truncate(mode)))
            .inspect_err(|_| remove(&t))?;
        match rename_noreplace(parent, &t, parent, name) {
            Ok(()) => return Ok(fd),
            // Another login was faster.
            Err(Errno::EEXIST) if attempt < 5 => remove(&t),
            Err(e) => {
                remove(&t);
                return Err(e);
            }
        }
        attempt += 1;
    }
}

/// The directory belongs to the user, who might play games with symlinks there.
fn make_area_runtime_directory(
    s: &Session,
    ur: &UserRecord,
    runtime: &str,
    area: &str,
) -> PamResult<String> {
    let fd = open(
        runtime,
        OFlag::O_CLOEXEC | OFlag::O_PATH | OFlag::O_DIRECTORY,
        Mode::empty(),
    )
    .map_err(|e| {
        s.error_errno(
            e,
            &format!("Unable to open runtime directory '{runtime}': %m"),
        )
    })?;
    let areas =
        mkdir_chown_open_directory(fd.as_fd(), "Areas", ur.uid, ur.gid(), 0o755).map_err(|e| {
            s.error_errno(
                e,
                &format!("Unable to create 'Areas' directory below '{runtime}': %m"),
            )
        })?;
    mkdir_chown_open_directory(areas.as_fd(), area, ur.uid, ur.gid(), 0o755).map_err(|e| {
        s.error_errno(
            e,
            &format!("Unable to create '{area}' directory below '{runtime}/Areas': %m"),
        )
    })?;
    Ok(path_join(&[runtime, "Areas", area]))
}

/// Some programs do not find the bus without it. It is only set if there is a socket, since D-Bus can be built without
/// buses for users.
fn export_legacy_dbus_address(s: &Session, runtime: &str) -> PamResult {
    match access(format!("{runtime}/bus").as_str(), AccessFlags::F_OK) {
        Ok(()) => s.update_environment(
            "DBUS_SESSION_BUS_ADDRESS",
            Some(&format!("unix:path={runtime}/bus")),
        ),
        Err(Errno::ENOENT) => Ok(()),
        Err(e) => {
            s.pam.syslog_errno(
                LOG_WARNING,
                e,
                &format!("Failed to check if {runtime}/bus exists, ignoring: %m"),
            );
            Ok(())
        }
    }
}

fn setup_runtime_directory(
    s: &Session,
    ur: &UserRecord,
    runtime: Option<&str>,
    area: Option<&str>,
) -> PamResult {
    let Some(runtime) = runtime else {
        // Switching to an area must not leave the main directory in use.
        return if area.is_some() {
            s.update_environment("XDG_RUNTIME_DIR", None)
        } else {
            Ok(())
        };
    };
    // Each area has services of its own. The directories go away with the whole runtime directory.
    let runtime = match area {
        Some(area) => make_area_runtime_directory(s, ur, runtime, area)?,
        None => runtime.to_owned(),
    };
    s.update_environment("XDG_RUNTIME_DIR", Some(&runtime))?;
    export_legacy_dbus_address(s, &runtime)
}

/// The home directory of an area. `None` to go on with the regular one, which the user is told about.
fn area_home(s: &Session, ur: &UserRecord, home: &str, area: &str) -> PamResult<Option<String>> {
    let j = path_join(&[home, "Areas", area]);
    let (ha, fd) = match chase(&j, None, ChaseFlags::MUST_BE_DIRECTORY).map(|c| (c.path, c.fd)) {
        Ok((path, Some(fd))) => (path, fd),
        r => {
            let e = r.err().unwrap_or(Errno::ENOENT);
            let message = format!(
                "Path '{j}' of requested user area '{area}' is not accessible, reverting to regular home directory"
            );
            s.pam
                .syslog_errno(LOG_WARNING, e, &format!("{message}: %m"));
            s.pam.info(&format!("{message}."));
            return Ok(None);
        }
    };
    let st = fstat(&fd).map_err(|e| {
        s.error_errno(
            e,
            &format!("Unable to fstat() target area directory '{ha}': %m"),
        )
    })?;
    if st.st_uid != ur.uid {
        let message = format!(
            "Path '{ha}' of requested user area '{area}' is not owned by user, reverting to regular home directory."
        );
        s.pam.syslog(LOG_ERR, &message);
        s.pam.info(&message);
        return Ok(None);
    }
    s.debug(&format!("Area '{area}' selected, setting $HOME to '{ha}'."));
    Ok(Some(ha))
}

/// An empty area is a request for none.
pub fn setup_environment(
    s: &Session,
    ur: &UserRecord,
    runtime: Option<&str>,
    area: Option<&str>,
) -> PamResult {
    let home = ur.home_directory();
    let mut area = area.filter(|a| !a.is_empty());
    let mut ha = None;
    if let Some(a) = area {
        ha = area_home(s, ur, home, a)?;
        if ha.is_none() {
            area = None;
        }
    }
    s.update_environment("XDG_AREA", area)?;
    s.update_environment("HOME", Some(ha.as_deref().unwrap_or(home)))?;
    setup_runtime_directory(s, ur, runtime, area)
}
