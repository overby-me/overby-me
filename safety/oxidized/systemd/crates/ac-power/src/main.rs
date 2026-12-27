//! systemd-ac-power: `src/ac-power/ac-power.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::battery_util::on_ac_power;
use sd_basic::string_util::yes_no;
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::battery_util::battery_is_discharging_and_low;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

#[derive(Default)]
struct Args {
    verbose: bool,
    low: bool,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-ac-power"],
    abstract_: "Report whether we are connected to an external power source.",
    man_pages: &["systemd-ac-power(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option("v", "verbose", "", "Show state as text"),
    option_long("low", "", "Check if battery is discharging and low"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "verbose" => args.verbose = true,
            "low" => args.low = true,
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
    Ok(Some(args))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let r = if args.low {
        battery_is_discharging_and_low()
            .map_err(|e| log_error_errno!(e, "Failed to read battery discharging + low status"))?
    } else {
        on_ac_power().map_err(|e| log_error_errno!(e, "Failed to read AC status"))?
    };
    if args.verbose {
        println!("{}", yes_no(r));
    }
    // Success stands for yes, so that shell scripts can test for it.
    Ok(!r as i32)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
