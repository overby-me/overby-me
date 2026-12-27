//! oomctl: `src/oom/oomctl.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::{Result, log_error_errno};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::{BUS_OOM_MGR, bus_call_method};
use sd_bus_shared::bus_message_util::bus_message_dump_fd;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, NO_PAGER, Opt, VERSION};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::verbs::{
    Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb, verb_default_noarg,
};
use sd_varlink::json::FormatFlags;

const OPTIONS: &[Opt] = &[HELP, VERSION, NO_PAGER, INTROSPECT_CLI];

static CLI: Cli<PagerFlags> = Cli {
    items: &[
        command(CommandDescription {
            names: &["oomctl"],
            abstract_: "Manage or inspect the userspace OOM killer.",
            man_pages: &["oomctl(1)"],
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_help,
            "help",
            &[],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::empty(),
            "",
        ),
        verb_default_noarg(
            verb_dump_state,
            "dump",
            "Output the current state of systemd-oomd",
        ),
    ],
    options: OPTIONS,
};

fn verb_help(_: &[String], _: usize, pager_flags: &mut PagerFlags) -> Result<i32> {
    CLI.command_print_help(Some(*pager_flags))
}

fn verb_dump_state(_: &[String], _: usize, pager_flags: &mut PagerFlags) -> Result<i32> {
    let bus =
        Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to connect system bus"))?;
    pager_open(*pager_flags);
    let reply = bus_call_method(&bus, &BUS_OOM_MGR, "DumpByFileDescriptor", &()).map_err(|e| {
        log_error_synthetic!(
            e.errno(),
            "Failed to dump context: {}",
            e.bus_error_message()
        )
    })?;
    bus_message_dump_fd(&reply)?;
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut pager_flags = PagerFlags::empty();
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => return CLI.command_print_help(Some(pager_flags)),
            "version" => {
                sd_shared::build::version();
                return Ok(0);
            }
            "no-pager" => pager_flags |= PagerFlags::DISABLE,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    CLI.dispatch_verb(&opts.args(), &mut pager_flags)
}

fn main() -> ExitCode {
    main_function(run)
}
