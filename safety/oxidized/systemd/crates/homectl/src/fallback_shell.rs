//! systemd-home-fallback-shell.
//!
//! After a login with ssh's own keys nobody has unlocked the home directory, and ssh lets no PAM module ask
//! for a password at that point. Homed therefore announces this program as the shell of users whose home is
//! not active. It asks for what is missing, activates the home, and then becomes the real shell.

use std::ffi::OsString;

use sd_basic::env_util::{getenv_bool, set_unset_env};
use sd_basic::path_util::path_extract_filename_full;
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_bus::names::BUS_ERROR_HOME_NOT_REFERENCED;
use sd_bus_shared::bus_locator::bus_call_method;
use sd_home_shared::bus_message_append_secret;
use sd_shared::log_error_synthetic;

use crate::secrets::{acquire_passed_secrets, handle_generic_user_record_error};
use crate::verbs::read_user_record;
use crate::{Context, failed};

pub fn is_fallback_shell(p: &str) -> bool {
    let p = match p.strip_prefix('-') {
        // The dash of a login shell may be in place of the first letter, too.
        Some("ystemd-home-fallback-shell") => return true,
        Some(p) => p,
        None => p,
    };
    p.rsplit('/').next() == Some("systemd-home-fallback-shell")
}

pub fn fallback_shell(argv: &[OsString], destination: String) -> Result<i32> {
    let c = Context::without_options(destination);
    let bus = c.acquire_bus()?;

    let mut secret = None;
    let mut n_tries = 0;
    let hr = loop {
        if n_tries >= 5 {
            return Err(log_error_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to activate home dir, even after {n_tries} tries."
            ));
        }
        n_tries += 1;

        // The empty name stands for the user who calls.
        let reply = bus_call_method(&bus, &c.bus_mgr(), "GetUserRecordByName", &("",))
            .map_err(|e| failed(&e, "Failed to inspect home"))?;
        let (hr, _) = read_user_record(&reply)?;
        if !hr.use_fallback {
            break hr;
        }

        let name = hr.user_name.as_deref().unwrap_or("");
        let secret = match &mut secret {
            Some(secret) => secret,
            None => secret.insert(acquire_passed_secrets(name)?),
        };
        while let Err(e) = c.slow_call(&bus, "ActivateHomeIfReferenced", |m| {
            m.append("")?;
            bus_message_append_secret(m, secret)
        })? {
            if e.has_name(BUS_ERROR_HOME_NOT_REFERENCED) {
                return Err(log_error_errno_field!(
                    e.errno(),
                    "Called without reference on home taken, can't operate."
                ));
            }
            handle_generic_user_record_error(name, secret, &e, false)?;
        }
    };

    let setenv = |name: &str, value: &str| {
        set_unset_env(name, Some(value), true)
            .map_err(|e| log_error_errno!(e, "Failed to set ${name}"))
    };

    // Set by pam_systemd_home if the session is only good for getting here.
    let incomplete = match getenv_bool("XDG_SESSION_INCOMPLETE") {
        Err(Errno::ENXIO) => false,
        r => r.map_err(|e| {
            log_error_errno!(
                e,
                "Failed to parse $XDG_SESSION_INCOMPLETE environment variable"
            )
        })?,
    };
    if incomplete {
        // As a session of the class "user" it gets a user@.service.
        bus.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1/session/self",
            Some("org.freedesktop.login1.Session"),
            "SetClass",
            &("user",),
        )
        .map_err(|e| failed(&e, "Failed to upgrade session"))?;
        setenv("XDG_SESSION_CLASS", "user")?;
        set_unset_env("XDG_SESSION_INCOMPLETE", None, true)
            .map_err(|e| log_error_errno!(e, "Failed to unset $XDG_SESSION_INCOMPLETE"))?;
    }
    drop(bus);

    let shell = hr.shell();
    let hd = hr.home_directory();
    if is_fallback_shell(shell) {
        return Err(log_error_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Primary shell of '{}' is fallback shell, refusing loop.",
            hr.user_name.as_deref().unwrap_or("(null)")
        ));
    }
    nix::unistd::chdir(hd)
        .map_err(|e| log_error_errno!(e, "Failed to change directory to home directory '{hd}'"))?;
    setenv("SHELL", shell)?;
    setenv("HOME", hd)?;
    for name in ["PASSWORD", "NEWPASSWORD", "PIN"] {
        set_unset_env(name, None, true)
            .map_err(|e| log_error_errno!(e, "Failed to unset ${name}"))?;
    }

    let (mut argv0, is_directory) = path_extract_filename_full(shell)
        .map_err(|e| log_error_errno!(e, "Unable to extract file name from '{shell}'"))?;
    if is_directory {
        return Err(log_error_synthetic!(
            Errno::EISDIR,
            "Shell '{shell}' is a path to a directory, refusing."
        ));
    }
    // It becomes a login shell if we are one.
    let our_argv0 = argv
        .first()
        .map(|a| a.to_string_lossy())
        .unwrap_or_default();
    if our_argv0.is_empty() || our_argv0.starts_with('-') {
        argv0.insert(0, '-');
    }

    let e = exec_shell(shell, argv0, argv.get(1..).unwrap_or_default());
    Err(log_error_errno!(e, "Failed to execute shell '{shell}'"))
}

/// execv() with arguments that may not be UTF-8.
fn exec_shell(shell: &str, argv0: String, args: &[OsString]) -> Errno {
    use std::os::unix::process::CommandExt;
    let e = std::process::Command::new(shell)
        .arg0(argv0)
        .args(args)
        .exec();
    sd_basic::errno::errno_of(&e)
}
