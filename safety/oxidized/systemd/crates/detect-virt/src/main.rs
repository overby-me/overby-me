//! systemd-detect-virt: `src/detect-virt/detect-virt.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::confidential_virt::{ConfidentialVirtualization, detect_confidential_virtualization};
use sd_basic::log::program_name;
use sd_basic::virt::{
    Virtualization, detect_container, detect_virtualization, detect_vm, running_in_chroot,
    running_in_userns,
};
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

enum Mode {
    AnyVirtualization,
    OnlyVm,
    OnlyContainer,
    OnlyChroot,
    OnlyPrivateUsers,
    OnlyCvm,
}

struct Args {
    quiet: bool,
    mode: Mode,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-detect-virt"],
    abstract_: "Detect execution in a virtualized environment.",
    man_pages: &["systemd-detect-virt(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option(
        "q",
        "quiet",
        "",
        "Don't output anything, just set return value",
    ),
    option(
        "c",
        "container",
        "",
        "Only detect whether we are run in a container",
    ),
    option_long(
        "private-users",
        "",
        "Only detect whether we are running in a user namespace",
    ),
    option("v", "vm", "", "Only detect whether we are run in a VM"),
    option(
        "r",
        "chroot",
        "",
        "Detect whether we are run in a chroot() environment",
    ),
    option_long(
        "list",
        "",
        "List all known and detectable types of virtualization",
    ),
    option_long(
        "cvm",
        "",
        "Only detect whether we are run in a confidential VM",
    ),
    option_long(
        "list-cvm",
        "",
        "List all known and detectable types of confidential virtualization",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        quiet: false,
        mode: Mode::AnyVirtualization,
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "quiet" => args.quiet = true,
            "container" => args.mode = Mode::OnlyContainer,
            "private-users" => args.mode = Mode::OnlyPrivateUsers,
            "vm" => args.mode = Mode::OnlyVm,
            "chroot" => args.mode = Mode::OnlyChroot,
            "list" => {
                Virtualization::ALL
                    .iter()
                    .for_each(|v| println!("{}", v.as_str()));
                return Ok(None);
            }
            "cvm" => args.mode = Mode::OnlyCvm,
            "list-cvm" => {
                ConfidentialVirtualization::ALL
                    .iter()
                    .for_each(|v| println!("{}", v.as_str()));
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
            "{} takes no arguments.",
            program_name()
        ));
    }
    Ok(Some(args))
}

/// The exit status is 0 if what was asked for was detected.
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let v = match args.mode {
        Mode::OnlyVm => detect_vm().map_err(|e| log_error_errno!(e, "Failed to check for VM"))?,
        Mode::OnlyContainer => {
            detect_container().map_err(|e| log_error_errno!(e, "Failed to check for container"))?
        }
        Mode::OnlyChroot => {
            let r = running_in_chroot()
                .map_err(|e| log_error_errno!(e, "Failed to check for chroot() environment"))?;
            return Ok(i32::from(!r));
        }
        Mode::OnlyPrivateUsers => {
            let r = running_in_userns()
                .map_err(|e| log_error_errno!(e, "Failed to check for user namespace"))?;
            return Ok(i32::from(!r));
        }
        Mode::OnlyCvm => {
            let c = detect_confidential_virtualization();
            if !args.quiet {
                println!("{}", c.as_str());
            }
            return Ok(i32::from(c == ConfidentialVirtualization::None));
        }
        Mode::AnyVirtualization => detect_virtualization()
            .map_err(|e| log_error_errno!(e, "Failed to check for virtualization"))?,
    };
    if !args.quiet {
        println!("{}", v.as_str());
    }
    Ok(i32::from(v == Virtualization::None))
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
