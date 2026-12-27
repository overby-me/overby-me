//! `src/systemctl/systemctl-compat-halt.c`: halt, poweroff and reboot. Their interface is sysvinit's
//! more than ours, new options belong into the verbs of systemctl.

use std::ffi::OsString;

use sd_basic::ansi_color::ansi_highlight_red;
use sd_basic::process_util::must_be_root;
use sd_basic::reboot_util::update_reboot_parameter_and_warn;
use sd_basic::sd_daemon::sd_booted;
use sd_basic::utmp_wtmp::utmp_put_shutdown;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning_errno};
use sd_shared::log_error_synthetic;
use sd_varlink::json::FormatFlags;

use crate::logind::{logind_check_inhibitors, logind_reboot, logind_schedule_shutdown};
use crate::start_unit::{action_metadata, verb_start};
use crate::systemctl::{Action, CLI, Context};
use crate::util::halt_now;

fn action_verb(a: Action) -> &'static str {
    action_metadata(a).map_or("", |m| m.verb)
}

/// Returns false if there is nothing else to do.
pub fn halt_parse_argv(c: &mut Context, argv: Vec<OsString>, log_level_shift: i32) -> Result<bool> {
    let mut opts = CLI
        .option_parser(argv)
        .namespace("halt")
        .log_level_shift(log_level_shift);
    while let Some(o) = opts.option_parse()? {
        match o {
            "help" => {
                let name = action_verb(c.action);
                CLI.command_print_help_full(Some(name), ansi_highlight_red(), Some(c.pager_flags))?;
                return Ok(false);
            }
            "halt" => c.action = Action::Halt,
            "poweroff" => {
                if c.action != Action::Reboot {
                    c.action = Action::Poweroff;
                }
            }
            "reboot" => c.action = Action::Reboot,
            "force" => c.force = 2,
            "wtmp-only" => c.dry_run = true,
            "no-wtmp" => c.no_wtmp = true,
            "no-wall" => c.no_wall = true,
            "no-sync" => c.no_sync = true,
            "i" | "h" => {}
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| false),
            #[expect(
                clippy::unreachable,
                reason = "the parser only returns options of the table, and each has an arm"
            )]
            _ => unreachable!("option {o} is in the table"),
        }
    }

    let args = opts.args();
    if c.action == Action::Reboot && args.len() <= 1 {
        update_reboot_parameter_and_warn(args.first().map(String::as_str), false)?;
    } else if !args.is_empty() {
        return Err(log_error_synthetic!(Errno::EINVAL, "Too many arguments."));
    }
    Ok(true)
}

pub fn halt_main(c: &mut Context) -> Result<i32> {
    let action = c.action;
    if c.force == 0 {
        // Always try logind first.
        let r = if c.when > 0 {
            logind_schedule_shutdown(c, action)
        } else {
            logind_check_inhibitors(c, action)?;
            logind_reboot(c, action)
        };
        match r {
            Ok(()) => return Ok(0),
            // It needs authentication, is not supported or already in progress.
            Err(e @ (Errno::EACCES | Errno::EOPNOTSUPP | Errno::EINPROGRESS)) => return Err(e),
            Err(_) => {}
        }

        // Without logind it is up to us, and as with it nobody waits until it is done.
        c.no_block = true;
        if !c.dry_run {
            return verb_start(&[], 0, c);
        }
    }

    must_be_root()?;

    if !c.no_wtmp {
        if sd_booted().unwrap_or(false) {
            log_debug!("Not writing utmp record, assuming that systemd-update-utmp is used.");
        } else if let Err(e) = utmp_put_shutdown() {
            log_warning_errno!(e, "Failed to write utmp record");
        }
    }

    if c.dry_run {
        return Ok(0);
    }
    halt_now(c, action)
        .map(|()| 0)
        .map_err(|e| log_error_errno!(e, "Failed to {}", action_verb(action)))
}
