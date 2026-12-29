//! `src/coredump/coredumpctl.c`: lists the core files in the journal, and retrieves them.

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

mod coredumpctl_core;
mod coredumpctl_debugger;
mod coredumpctl_info;
mod coredumpctl_journal;
mod coredumpctl_list;
mod coredumpctl_util;

use std::ffi::OsString;
use std::process::ExitCode;

use nix::mount::MntFlags;
use sd_basic::ansi_color::{ansi_highlight_red, ansi_normal};
use sd_basic::extract_word::ExtractFlags;
use sd_basic::glob_util::glob_extend;
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::mount_util::umount_recursive;
use sd_basic::parse_util::safe_atou;
use sd_basic::strv::strv_split_full;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, parse_timestamp};
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno, log_error_errno_field};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_message_new_method_call};
use sd_bus_shared::bus_util::{bus_log_create_error, bus_log_parse_error};
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_journal::logs_show::journal_browse_prepare;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, NO_LEGEND, NO_PAGER, Opt, VERSION, option, option_long,
    option_short,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_json_argument, parse_path_argument};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;

use coredumpctl_core::verb_dump_core;
use coredumpctl_debugger::verb_run_debug;
use coredumpctl_list::verb_dump_list;

const SHORT_BUS_CALL_TIMEOUT_USEC: Usec = 3 * USEC_PER_SEC;

pub struct Args {
    since: Usec,
    until: Usec,
    field: Option<String>,
    debugger: Option<String>,
    debugger_args: Vec<String>,
    directory: Option<String>,
    file: Vec<String>,
    json_format_flags: FormatFlags,
    pager_flags: PagerFlags,
    legend: bool,
    rows_max: Option<u32>,
    output: Option<String>,
    reverse: bool,
    quiet: bool,
    all: bool,
    root: Option<String>,
    image: Option<String>,
    image_policy: Option<ImagePolicy>,
}

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    NO_LEGEND,
    option_long("debugger", "DEBUGGER", "Use the given debugger"),
    option(
        "A",
        "debugger-arguments",
        "…",
        "Pass the given arguments to the debugger",
    ),
    option_long("file", "PATH", "Use journal file"),
    option("o", "output", "FILE", "Write output to FILE"),
    option("S", "since", "DATE", "Only print coredumps since the date"),
    option("U", "until", "DATE", "Only print coredumps until the date"),
    option(
        "F",
        "field",
        "FIELD",
        "List all values a certain field takes",
    ),
    option_short("1", "", "Show information about most recent entry only"),
    option_short("n", "INT", "Show at most this many rows"),
    option("D", "directory", "DIR", "Use journal files from directory"),
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("image", "PATH", "Operate on disk image as filesystem root"),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option("r", "reverse", "", "Show the newest entries first"),
    option(
        "q",
        "quiet",
        "",
        "Do not show info messages and privilege warning",
    ),
    JSON,
    option_long("all", "", "Look at all journal files instead of local ones"),
    INTROSPECT_CLI,
];

const MATCHES: &[&str] = &["[MATCHES…]"];
const NO_FLAGS: VerbFlags = VerbFlags::empty();

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["coredumpctl"],
            abstract_: "List or retrieve coredumps from the journal.",
            man_pages: &["coredumpctl(1)"],
            ..CommandDescription::EMPTY
        }),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
        verb(
            verb_dump_list,
            "list",
            MATCHES,
            VERB_ANY,
            VERB_ANY,
            VerbFlags::DEFAULT,
            "List available coredumps",
        ),
        verb(
            verb_dump_list,
            "info",
            MATCHES,
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Show detailed information about one or more coredumps",
        ),
        verb(
            verb_dump_core,
            "dump",
            MATCHES,
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Print first matching coredump to stdout",
        ),
        verb(
            verb_run_debug,
            "debug",
            MATCHES,
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Start a debugger for the first matching coredump",
        ),
        verb(
            verb_run_debug,
            "gdb",
            MATCHES,
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "",
        ),
    ],
    options: OPTIONS,
};

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

/// Returns what is left of the command line, or `None` if there is nothing more to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    let parse_date = |arg: &str| {
        parse_timestamp(arg).map_err(|e| log_error_errno!(e, "Failed to parse timestamp '{arg}'"))
    };

    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "debugger" => args.debugger = Some(opts.arg().to_owned()),
            "debugger-arguments" => {
                args.debugger_args = strv_split_full(opts.arg(), None, ExtractFlags::UNQUOTE)
                    .map_err(|e| {
                        log_error_errno!(e, "Failed to parse debugger arguments '{}'", opts.arg())
                    })?;
            }
            "file" => glob_extend(&mut args.file, opts.arg(), libc::GLOB_NOCHECK)
                .map_err(|e| log_error_errno!(e, "Failed to add paths"))?,
            "output" => {
                if args.output.is_some() {
                    log_error!("Cannot set output more than once.");
                    return Err(Errno::EINVAL);
                }
                args.output = Some(opts.arg().to_owned());
            }
            "since" => args.since = parse_date(opts.arg())?,
            "until" => args.until = parse_date(opts.arg())?,
            "field" => {
                if args.field.is_some() {
                    log_error!("Cannot use --field/-F more than once.");
                    return Err(Errno::EINVAL);
                }
                args.field = Some(opts.arg().to_owned());
            }
            "1" => {
                args.rows_max = Some(1);
                args.reverse = true;
            }
            "n" => match safe_atou(opts.arg()) {
                Ok(n) if n >= 1 => args.rows_max = Some(n),
                r => {
                    log_error!("Invalid numeric parameter to -n: {}", opts.arg());
                    return Err(r.err().unwrap_or(Errno::EINVAL));
                }
            },
            "directory" => args.directory = Some(opts.arg().to_owned()),
            "root" => args.root = parse_path_argument(opts.arg(), false)?,
            "image" => args.image = parse_path_argument(opts.arg(), false)?,
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(opts.arg())?),
            "reverse" => args.reverse = true,
            "quiet" => args.quiet = true,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "all" => args.all = true,
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    if args.since != USEC_INFINITY && args.until != USEC_INFINITY && args.since > args.until {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--since= must be before --until=."
        ));
    }
    if [&args.directory, &args.image, &args.root]
        .into_iter()
        .flatten()
        .count()
        > 1
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Please specify either --root=, --image= or -D/--directory=, the combination of these options is \
             not supported."
        ));
    }
    Ok(Some(opts.args()))
}

/// How many core files are being processed right now.
fn check_units_active(args: &Args) -> Result<usize> {
    if args.quiet {
        return Ok(0);
    }

    let bus = match Bus::open_system() {
        Err(Errno::ENOENT) => {
            log_debug!("D-Bus is not running, skipping active unit check");
            return Ok(0);
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to acquire bus"))?,
    };

    let mut m = bus_message_new_method_call(&bus, &BUS_SYSTEMD_MGR, "ListUnitsByPatterns")
        .map_err(bus_log_create_error)?;
    let no_states: &[&str] = &[];
    let patterns: &[&str] = &["systemd-coredump@*.service"];
    m.append_args(&(no_states, patterns))
        .map_err(bus_log_create_error)?;
    let reply = bus.call(m, SHORT_BUS_CALL_TIMEOUT_USEC).map_err(|e| {
        log_error_errno_field!(
            e.errno(),
            "Failed to check if any systemd-coredump@.service units are running: {}",
            e.bus_error_message()
        )
    })?;

    type Unit<'a> = (
        String,
        String,
        String,
        String,
        String,
        String,
        sd_bus::ObjectPath<'a>,
        u32,
        String,
        sd_bus::ObjectPath<'a>,
    );
    let units = reply.read::<Vec<Unit<'_>>>().map_err(bus_log_parse_error)?;
    let active = units.iter().filter(|(id, _, _, state, substate, ..)| {
        let found = !["inactive", "dead", "failed"].contains(&state.as_str());
        let not = if found { "" } else { "not " };
        log_debug!("Unit {id} is {state}/{substate}, {not}counting it.");
        found
    });
    Ok(active.count())
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    // SAFETY: there are no other threads.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
    log_setup();

    let mut args = Args {
        since: USEC_INFINITY,
        until: USEC_INFINITY,
        field: None,
        debugger: None,
        debugger_args: Vec::new(),
        directory: None,
        file: Vec::new(),
        json_format_flags: FormatFlags::OFF,
        pager_flags: PagerFlags::empty(),
        legend: true,
        rows_max: None,
        output: None,
        reverse: false,
        quiet: false,
        all: false,
        root: None,
        image: None,
        image_policy: None,
    };
    let Some(verb_args) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };

    journal_browse_prepare();
    let units_active = check_units_active(&args).unwrap_or(0);

    let mut mounted = None;
    if let Some(image) = &args.image {
        use DissectImageFlags as F;
        let flags = F::GENERIC_ROOT
            | F::REQUIRE_ROOT
            | F::RELAX_VAR_CHECK
            | F::VALIDATE_OS
            | F::ALLOW_USERSPACE_VERITY;
        let (dir, _, loop_device) =
            mount_image_privately_interactively(image, args.image_policy.as_ref(), flags)?;
        args.root = Some(dir.clone());
        mounted = Some((dir, loop_device));
    }

    let r = CLI.dispatch_verb(&verb_args, &mut args);

    if units_active > 0 {
        println!(
            "{}-- Notice: {units_active} systemd-coredump@.service {}, output may be incomplete.{}",
            ansi_highlight_red(),
            if units_active == 1 {
                "unit is running"
            } else {
                "units are running"
            },
            ansi_normal()
        );
    }
    if let Some((dir, _loop_device)) = mounted {
        let _ = umount_recursive(&dir, MntFlags::empty());
    }
    r
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
