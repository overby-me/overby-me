//! systemd-oomd: `src/oom/oomd.c`

#[macro_use(print)]
extern crate sd_basic;

sd_basic::link_shared_library!();

mod oomd_conf;
mod oomd_manager;
mod oomd_manager_bus;
mod oomd_util;

use std::ffi::OsString;
use std::os::fd::{FromRawFd, OwnedFd};
use std::process::ExitCode;

use sd_basic::cgroup_util::{CGroupMask, cg_mask_supported};
use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::fileio::get_proc_field;
use sd_basic::parse_util::safe_atou64;
use sd_basic::psi_util::is_pressure_supported;
use sd_basic::sd_daemon::sd_listen_fds;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning};
use sd_daemon_shared::bus_object::bus_introspect_implementations;
use sd_daemon_shared::daemon::event_loop;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::json::FormatFlags;

use oomd_manager::{manager_new, manager_start};
use oomd_manager_bus::BUS_OBJECTS;

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option(
        "n",
        "dry-run",
        "",
        "Only print destructive actions instead of doing them",
    ),
    option_long(
        "bus-introspect",
        "PATH",
        "Write D-Bus XML introspection data",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-oomd"],
        abstract_: "Run the userspace out-of-memory (OOM) killer.",
        man_pages: &["systemd-oomd(8)"],
        ..CommandDescription::EMPTY
    })],
    options: OPTIONS,
};

/// Whether to only pretend, `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<bool>> {
    let mut dry_run = false;
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "dry-run" => dry_run = true,
            "bus-introspect" => {
                print!(
                    "{}",
                    bus_introspect_implementations(opts.arg(), &BUS_OBJECTS)?
                );
                return Ok(None);
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program takes no arguments."
        ));
    }
    Ok(Some(dry_run))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(dry_run) = parse_argv(argv)? else {
        return Ok(0);
    };

    let n = sd_listen_fds(false)
        .map_err(|e| log_error_errno!(e, "Failed to determine number of listening fds"))?;
    if n > 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Received too many file descriptors"
        ));
    }
    // SAFETY: the service manager gave us the descriptor, nobody else uses it.
    let fd = (n == 1).then(|| unsafe { OwnedFd::from_raw_fd(3) });

    let swap = get_proc_field("/proc/meminfo", "SwapTotal")
        .map_err(|e| log_error_errno!(e, "Failed to get SwapTotal from /proc/meminfo"))?;
    if safe_atou64(swap.trim_end_matches(" kB")).unwrap_or(0) == 0 {
        log_warning!("No swap; memory pressure usage will be degraded");
    }
    if !is_pressure_supported().unwrap_or(false) {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Pressure Stall Information (PSI) is not supported"
        ));
    }
    let mask = cg_mask_supported()
        .map_err(|e| log_error_errno!(e, "Failed to get supported cgroup controllers"))?;
    if !mask.contains(CGroupMask::MEMORY) {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Requires the cgroup memory controller."
        ));
    }

    let mut m = manager_new().map_err(|e| log_error_errno!(e, "Failed to create manager"))?;
    manager_start(&mut m, dry_run, fd)
        .map_err(|e| log_error_errno!(e, "Failed to start up daemon"))?;

    let _notify = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);
    log_debug!(
        "systemd-oomd started{}.",
        if dry_run { " in dry run mode" } else { "" }
    );

    event_loop(&mut m).map_err(|e| log_error_errno!(e, "Event loop failed"))?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
