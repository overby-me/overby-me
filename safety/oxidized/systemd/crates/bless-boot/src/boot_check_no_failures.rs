//! systemd-boot-check-no-failures: `src/bless-boot/boot-check-no-failures.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::{Result, log_error_errno, log_error_errno_field, log_info, log_notice};
use sd_bus::{Bus, Variant};
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::json::FormatFlags;

const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-boot-check-no-failures"],
        abstract_: "Verify system operational state.",
        man_pages: &["systemd-boot-check-no-failures.service(8)"],
        ..CommandDescription::EMPTY
    })],
    options: OPTIONS,
};

/// Whether to go on.
fn parse_argv(argv: Vec<OsString>) -> Result<bool> {
    let mut opts = CLI.option_parser(argv);
    let Some(option) = opts.option_parse()? else {
        return Ok(true);
    };
    match option {
        "help" => {
            CLI.command_print_help(None)?;
        }
        "version" => sd_shared::build::version(),
        _ => {
            CLI.introspect_cli(FormatFlags::OFF)?;
        }
    }
    Ok(false)
}

/// The exit status, 1 if units have failed.
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if !parse_argv(argv)? {
        return Ok(0);
    }
    let bus =
        Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to connect to system bus"))?;
    let n = bus
        .get_property(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            "NFailedUnits",
        )
        .and_then(|m| Ok(m.read::<Variant<u32>>()?.0))
        .map_err(|e| {
            log_error_errno_field!(e, "Failed to get failed units counter: {e}");
            e.errno()
        })?;
    if n > 0 {
        log_notice!("Health check: {n} units have failed.");
    } else {
        log_info!("Health check: no failed units.");
    }
    Ok((n > 0).into())
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
