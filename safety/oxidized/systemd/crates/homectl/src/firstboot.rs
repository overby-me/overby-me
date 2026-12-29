//! `homectl firstboot`: users from credentials, or the first one interactively.

use std::fs::File;
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::ansi_color::{ansi_grey, ansi_normal};
use sd_basic::env_util::getenv_bool;
use sd_basic::fd_util::stdio_fds;
use sd_basic::firstboot_util::{FirstBootMode, firstboot_mode_from_cmdline};
use sd_basic::fs_util::xopenat;
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::plymouth_util::plymouth_hide_splash;
use sd_basic::prompt_util::{Prompt, PromptFlags, chrome_hide, chrome_show, prompt_loop};
use sd_basic::terminal_util::{TerminalResetFlags, terminal_reset_defensive_locked};
use sd_basic::user_util::{ValidUserFlags, valid_user_group_name};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_info, log_notice, log_warning, log_warning_errno,
};
use sd_shared::pretty_print::terminal_urlify;
use sd_shared::prompt_util::mute_console;
use sd_userdb::user_record::disposition_bit;
use sd_userdb::userdb::{UserDBFlags, userdb_all, userdb_by_name, userdb_iterator_get};
use sd_userdb::{UserDBMatch, UserDisposition};
use sd_varlink::json::{self, Kind, ParseError, ParseFlags, Value};

use crate::homectl_prompts::{prompt_groups, prompt_shell};
use crate::signing_keys::{add_signing_keys_from_credentials, enumerate_credentials};
use crate::verbs::{create_home_common, register_home_common};
use crate::{Context, gather};

/// Returns how many users there were.
fn create_or_register_from_credentials(c: &Context) -> Result<i32> {
    let Some((fd, names)) = enumerate_credentials()? else {
        return Ok(0);
    };

    let mut ret = Ok(0);
    let mut n_processed = 0;
    for name in &names {
        let (create, e) = if let Some(e) = name.strip_prefix("home.create.") {
            (true, e)
        } else if let Some(e) = name.strip_prefix("home.register.") {
            (false, e)
        } else {
            continue;
        };
        if !valid_user_group_name(e, ValidUserFlags::empty()) {
            log_notice!(
                "Skipping over credential with name that is not a suitable user name: {name}"
            );
            continue;
        }

        let identity = xopenat(fd.as_fd(), name, OFlag::O_RDONLY | OFlag::O_CLOEXEC)
            .map_err(|errno| ParseError {
                errno,
                line: 0,
                column: 0,
            })
            .and_then(|f| {
                json::parse_file(&mut File::from(f), Some(name), ParseFlags::MUST_BE_OBJECT)
            });
        let mut identity = match identity {
            Ok(identity) => identity,
            Err(e) => {
                log_warning_errno!(
                    e.errno,
                    "[{name}:{}:{}] Failed to parse user record in credential, ignoring",
                    e.line,
                    e.column
                );
                continue;
            }
        };

        match identity.get("userName").map(Value::kind) {
            Some(Kind::String(un)) if un == e => {}
            Some(Kind::String(un)) => {
                log_warning!(
                    "User record from credential '{name}' contains 'userName' field ({un}) that doesn't match credential name ({e}), ignoring."
                );
                continue;
            }
            Some(_) => {
                log_warning!(
                    "User record from credential '{name}' contains 'userName' field of invalid type, ignoring."
                );
                continue;
            }
            None => json::set_field(&mut identity, "userName", e.into())
                .map_err(|e| log_warning_errno!(e, "Failed to set userName field"))?,
        }

        log_notice!("Processing user '{e}' from credentials.");
        let r = if create {
            create_home_common(c, Some(&identity), false)
        } else {
            register_home_common(c, None, &identity)
        };
        n_processed += i32::from(r.is_ok());
        gather(&mut ret, r);
    }
    ret.map(|_| n_processed)
}

fn has_regular_user() -> Result<bool> {
    let m = UserDBMatch {
        disposition_mask: disposition_bit(UserDisposition::Regular),
        ..Default::default()
    };
    let mut iterator = userdb_all(Some(&m), UserDBFlags::SUPPRESS_SHADOW)
        .map_err(|e| log_error_errno!(e, "Failed to create user enumerator"))?;
    match userdb_iterator_get(&mut iterator, Some(&m)) {
        Ok(_) => Ok(true),
        Err(Errno::ESRCH) => Ok(false),
        Err(e) => Err(log_error_errno!(e, "Failed to enumerate users")),
    }
}

fn username_is_ok(name: &str) -> Result<bool> {
    if !valid_user_group_name(name, ValidUserFlags::empty()) {
        log_notice!("Specified user name is not a valid UNIX user name, try again: {name}");
        return Ok(false);
    }
    match userdb_by_name(name, None, UserDBFlags::SUPPRESS_SHADOW) {
        Err(Errno::ESRCH) => Ok(true),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to check if specified user '{name}' already exists"
        )),
        Ok(_) => {
            log_notice!("Specified user '{name}' exists already, try again.");
            Ok(false)
        }
    }
}

/// What the terminal gets back at the end.
struct Chrome;

impl Drop for Chrome {
    fn drop(&mut self) {
        chrome_hide();
        println!(
            "\n{}Exiting user account creation tool.{}\n",
            ansi_grey(),
            ansi_normal()
        );
        let _ = std::io::Write::flush(&mut sd_basic::stdio::stdout());
    }
}

fn create_interactively(c: &mut Context) -> Result<i32> {
    if !c.prompt_new_user {
        log_debug!("Prompting for user creation was not requested.");
        return Ok(0);
    }

    // Muting the console first would garble the screen.
    let _ = plymouth_hide_splash();
    let _mute_console_link = c.mute_console.then(|| mute_console().ok());
    let _ = terminal_reset_defensive_locked(stdio_fds()[1], TerminalResetFlags::empty());
    if c.chrome {
        chrome_show("Create a User Account", None, terminal_urlify);
    }
    let _chrome = Chrome;

    if emoji_enabled() {
        print!("{} ", glyph(Glyph::Home));
    }
    println!("Please create your user account!\n");

    let username = prompt_loop(Prompt {
        text: "Please enter user name to create",
        emoji: Some(Glyph::Idcard),
        ellipsize_percentage: 60,
        n_columns: Some(3),
        column_width: Some(20),
        is_valid: Some(&mut username_is_ok),
        flags: PromptFlags::MAY_SKIP | PromptFlags::SILENT_VALIDATE,
        ..Default::default()
    })?;
    let Some(username) = username.filter(|u| !u.is_empty()) else {
        return Ok(0);
    };

    let mut set = |field: &str, value: Value| {
        json::set_field(&mut c.identity_extra, field, value)
            .map_err(|e| log_error_errno!(e, "Failed to set {field} field"))
    };
    set("userName", username.as_str().into())?;
    // There is no command line here to add --enforce-password-policy=no to, and who installs a system most
    // likely owns it. A weak password is still complained about, and has to be repeated.
    set("enforcePasswordPolicy", false.into())?;

    if c.prompt_groups {
        println!();
        let groups = prompt_groups(&username)?;
        if !groups.is_empty() {
            set("memberOf", json::strv(&groups))?;
        }
    }
    if c.prompt_shell {
        println!();
        if let Some(shell) = prompt_shell(&username)?.filter(|s| !s.is_empty()) {
            log_info!("Selected {shell} as the shell for user {username}");
            set("shell", shell.into())?;
        }
    }
    println!();

    create_home_common(c, None, false)?;
    log_info!("Successfully created account '{username}'.");
    Ok(0)
}

pub fn verb_firstboot(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let mode = firstboot_mode_from_cmdline().map_err(|(e, bad)| {
        let bad = bad
            .map(|b| format!(" (invalid value '{b}')"))
            .unwrap_or_default();
        log_error_errno!(
            e,
            "Failed to parse systemd.firstboot= kernel command line argument{bad}"
        )
    })?;
    if matches!(mode, FirstBootMode::No | FirstBootMode::Headless) {
        log_debug!(
            "Found systemd.firstboot={mode} kernel command line argument, turning off all prompts."
        );
        c.prompt_new_user = false;
    }

    let mut ret = Ok(0);
    gather(&mut ret, add_signing_keys_from_credentials(c));
    let r = create_or_register_from_credentials(c);
    let mut existing_users = r.is_ok_and(|n| n > 0);
    gather(&mut ret, r);

    match getenv_bool("SYSTEMD_HOME_FIRSTBOOT_OVERRIDE") {
        Ok(false) => return Ok(0),
        Ok(true) => {}
        Err(e) => {
            if e != Errno::ENXIO {
                log_warning_errno!(
                    e,
                    "Failed to parse $SYSTEMD_HOME_FIRSTBOOT_OVERRIDE, ignoring"
                );
            }
            existing_users = existing_users || has_regular_user()?;
            if existing_users {
                log_info!(
                    "Regular user already present in user database, skipping interactive user creation."
                );
                return Ok(0);
            }
        }
    }

    gather(&mut ret, create_interactively(c));
    ret
}
