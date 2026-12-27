//! systemd-battery-check: `src/battery-check/battery-check.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::process::ExitCode;
use std::time::Duration;

use nix::fcntl::OFlag;
use sd_basic::ansi_color::{ANSI_HIGHLIGHT_RED, ANSI_NORMAL};
use sd_basic::glyph_util::{Glyph, glyph, glyph_full};
use sd_basic::log::{LOG_DEBUG, LOG_EMERG, LOG_WARNING, program_name};
use sd_basic::plymouth_util::{errno_is_no_plymouth, plymouth_send_raw};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool};
use sd_basic::sd_messages::{SD_MESSAGE_BATTERY_LOW_POWEROFF, SD_MESSAGE_BATTERY_LOW_WARNING};
use sd_basic::terminal_util::open_terminal;
use sd_basic::{Errno, Result, log_full_errno, log_info, log_struct, log_warning_errno};
use sd_shared::battery_util::battery_is_discharging_and_low;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const BATTERY_LOW_MESSAGE: &str = "Battery level critically low. Please connect your charger or the system will \
                                   power off in 10 seconds.";
const BATTERY_RESTORED_MESSAGE: &str = "A.C. power restored, continuing.";

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-battery-check"],
    abstract_: "Check battery level to see whether there's enough charge.",
    man_pages: &["systemd-battery-check(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn plymouth_send_message(mode: &str, message: &str) {
    let mut packet = Vec::new();
    for (command, text) in [(b'C', mode), (b'M', message)] {
        packet.extend([command, 2, text.len() as u8 + 1]);
        packet.extend(text.as_bytes());
        packet.push(0);
    }
    // Rather lose the message than wait for plymouth.
    if let Err(e) = plymouth_send_raw(&packet, libc::SOCK_NONBLOCK) {
        let level = if errno_is_no_plymouth(e) {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno!(level, e, "Failed to communicate with plymouth");
    }
}

/// Returns false if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<bool> {
    let mut opts = CLI.option_parser(argv);
    if let Some(c) = opts.option_parse()? {
        match c {
            "help" => CLI.command_print_help(None)?,
            "version" => {
                sd_shared::build::version();
                0
            }
            "introspect-cli" => CLI.introspect_cli(FormatFlags::OFF)?,
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        };
        return Ok(false);
    }
    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "{} takes no argument.",
            program_name()
        ));
    }
    Ok(true)
}

fn print(console: &Option<OwnedFd>, text: &str) {
    if let Some(fd) = console {
        let _ = nix::unistd::write(fd, text.as_bytes());
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if !parse_argv(argv)? {
        return Ok(0);
    }

    let doit =
        match proc_cmdline_get_bool("systemd.battery_check", ProcCmdlineFlags::STRIP_RD_PREFIX) {
            Ok(b) => b.unwrap_or(true),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to parse systemd.battery_check= kernel command line option, ignoring"
                );
                true
            }
        };
    if !doit {
        log_info!(
            "Checking battery status and AC power existence is disabled by the kernel command line, skipping execution."
        );
        return Ok(0);
    }

    match battery_is_discharging_and_low() {
        Ok(true) => {}
        Ok(false) => return Ok(0),
        Err(e) => {
            log_warning_errno!(e, "Failed to check battery status, ignoring");
            return Ok(0);
        }
    }

    log_struct!(
        LOG_EMERG,
        ["MESSAGE_ID" => SD_MESSAGE_BATTERY_LOW_WARNING],
        "{} {BATTERY_LOW_MESSAGE}",
        glyph(Glyph::LowBattery)
    );
    let console = open_terminal(
        "/dev/console",
        OFlag::O_WRONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
    )
    .map_err(|e| log_warning_errno!(e, "Failed to open console, ignoring"))
    .ok();
    let warning = |glyph: &str| format!("{glyph} {BATTERY_LOW_MESSAGE}");
    print(
        &console,
        &format!(
            "{ANSI_HIGHLIGHT_RED}{}{ANSI_NORMAL}\n",
            warning(glyph_full(Glyph::LowBattery, false))
        ),
    );
    plymouth_send_message("shutdown", &warning(glyph_full(Glyph::LowBattery, true)));

    std::thread::sleep(Duration::from_secs(10));

    // Failure is what makes the unit power off the system.
    let low = battery_is_discharging_and_low().map_err(|e| {
        log_warning_errno!(
            e,
            "Failed to check battery status, assuming not charged yet, powering off"
        )
    })?;
    if low {
        log_struct!(
            LOG_EMERG,
            ["MESSAGE_ID" => SD_MESSAGE_BATTERY_LOW_POWEROFF],
            "Battery level critically low, powering off."
        );
        return Ok(1);
    }

    log_info!("{BATTERY_RESTORED_MESSAGE}");
    print(&console, &format!("{BATTERY_RESTORED_MESSAGE}\n"));
    plymouth_send_message("boot-up", BATTERY_RESTORED_MESSAGE);
    Ok(0)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
