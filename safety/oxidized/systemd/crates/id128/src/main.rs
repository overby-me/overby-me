//! systemd-id128: `src/id128/id128.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::id128::{
    Id128, id128_from_string_nonzero, sd_id128_from_string, sd_id128_get_app_specific,
    sd_id128_get_boot, sd_id128_get_invocation, sd_id128_get_machine,
    sd_id128_get_machine_app_specific, sd_id128_randomize,
};
use sd_basic::id128_print::{
    Id128PrettyPrintMode as Mode, id128_pretty_print, id128_pretty_print_sample,
};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::gpt::{
    GPT_PARTITION_TYPE_TABLE, SD_GPT_VAR, gpt_partition_type_from_string,
    gpt_partition_type_uuid_to_string,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, LOWERCASE_J, NO_LEGEND, NO_PAGER, Opt, VERSION, option, option_long,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::parse_json_argument;
use sd_shared::pretty_print::terminal_urlify;
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb, verb_noarg,
};
use sd_varlink::json::{self, Builder, FormatFlags};

struct Args {
    mode: Mode,
    app: Option<Id128>,
    value: bool,
    pager_flags: PagerFlags,
    legend: bool,
    json_format_flags: FormatFlags,
}

const ITEMS: &[Item<Args>] = &[
    command(CommandDescription {
        names: &["systemd-id128"],
        abstract_: "Generate and print 128-bit identifiers.",
        man_pages: &["systemd-id128(1)"],
        ..CommandDescription::EMPTY
    }),
    verb_noarg(verb_new, "new", "Generate a new ID"),
    verb_noarg(
        verb_machine_id,
        "machine-id",
        "Print the ID of current machine",
    ),
    verb_noarg(verb_boot_id, "boot-id", "Print the ID of current boot"),
    verb_noarg(
        verb_invocation_id,
        "invocation-id",
        "Print the ID of current invocation",
    ),
    verb_noarg(
        verb_var_uuid,
        "var-partition-uuid",
        "Print the UUID for the /var/ partition",
    ),
    verb(
        verb_show,
        "show",
        &["[NAME|UUID]"],
        VERB_ANY,
        VERB_ANY,
        VerbFlags::empty(),
        "Print one or more UUIDs",
    ),
    verb(
        verb_help,
        "help",
        &[],
        VERB_ANY,
        VERB_ANY,
        VerbFlags::empty(),
        "Show this help",
    ),
];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    NO_LEGEND,
    option_long(
        "json",
        "FORMAT",
        "Output inspection data in JSON (takes one of pretty, short, off)",
    ),
    LOWERCASE_J,
    option("p", "pretty", "", "Generate samples of program code"),
    option("P", "value", "", "Only print the value"),
    option("a", "app-specific", "ID", "Generate app-specific IDs"),
    option("u", "uuid", "", "Output in UUID format"),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn print_id(args: &Args, id: Id128) -> Result<i32> {
    if !args.json_format_flags.enabled() {
        id128_pretty_print(id, args.mode, &terminal_urlify);
        return Ok(0);
    }
    let value = if args.mode == Mode::Id128 {
        json::id128(&id.bytes)
    } else {
        json::uuid(&id.bytes)
    };
    let v = Builder::new().pair("id", value).build();
    json::dump_stdout(Some(&v), args.json_format_flags)
        .map_err(|e| log_error_errno!(e, "Failed to print JSON"))?;
    Ok(0)
}

fn refuse_app_specific(args: &Args, verb: &str) -> Result {
    if args.app.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Verb \"{verb}\" cannot be combined with --app-specific=."
        ));
    }
    Ok(())
}

fn verb_new(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    refuse_app_specific(args, &argv[0])?;
    print_id(args, sd_id128_randomize())
}

fn print_id_of(args: &Args, what: &str, get: fn() -> Result<Id128>) -> Result<i32> {
    let id = get().and_then(|id| match args.app {
        Some(app) => sd_id128_get_app_specific(id, app),
        None => Ok(id),
    });
    let kind = if args.app.is_some() {
        "app-specific "
    } else {
        ""
    };
    print_id(
        args,
        id.map_err(|e| log_error_errno!(e, "Failed to get {kind}{what}"))?,
    )
}

fn verb_machine_id(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    print_id_of(args, "machine-ID", sd_id128_get_machine)
}

fn verb_boot_id(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    print_id_of(args, "boot-ID", sd_id128_get_boot)
}

fn verb_invocation_id(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    refuse_app_specific(args, &argv[0])?;
    let id = sd_id128_get_invocation()
        .map_err(|e| log_error_errno!(e, "Failed to get invocation-ID"))?;
    print_id(args, id)
}

/// The Discoverable Partitions Specification derives it from the machine ID.
fn verb_var_uuid(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    refuse_app_specific(args, &argv[0])?;
    let id = sd_id128_get_machine_app_specific(SD_GPT_VAR)
        .map_err(|e| log_error_errno!(e, "Failed to generate machine-specific /var/ UUID"))?;
    print_id(args, id)
}

fn show_one(
    args: &Args,
    table: &mut Option<Table>,
    name: Option<&str>,
    uuid: Id128,
    first: bool,
) -> Result {
    let name = name.unwrap_or("XYZ");
    if args.mode == Mode::Pretty {
        id128_pretty_print_sample(
            &name.replace('-', "_").to_ascii_uppercase(),
            uuid,
            &terminal_urlify,
        );
        if !first {
            println!();
        }
        return Ok(());
    }
    if args.value {
        return print_id(args, uuid).map(drop);
    }

    let table = table.get_or_insert_with(|| {
        let mut t = Table::new(&["name", "id"]);
        t.set_width(0);
        t
    });
    let id = if args.mode == Mode::Id128 {
        CellData::Id128(uuid)
    } else {
        CellData::Uuid(uuid)
    };
    table.add_many([Cell::string(name), Cell::new(id)]);
    Ok(())
}

fn verb_show(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let ids = &argv[1..];
    if args.value && args.json_format_flags.enabled() && ids.len() != 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "'show --value --json=' requires exactly one argument."
        ));
    }

    let mut table = None;
    for (i, p) in ids.iter().enumerate() {
        let (mut uuid, name) = match sd_id128_from_string(p) {
            Ok(uuid) => (uuid, gpt_partition_type_uuid_to_string(uuid)),
            Err(_) => {
                let t = gpt_partition_type_from_string(p).inspect_err(|e| {
                    log_error_errno_field!(e, "Unknown identifier \"{p}\".");
                })?;
                (t.uuid, Some(p.as_str()))
            }
        };
        if let Some(app) = args.app {
            uuid = sd_id128_get_app_specific(uuid, app)?;
        }
        show_one(args, &mut table, name, uuid, i == 0)?;
    }
    if ids.is_empty() {
        if args.app.is_some() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "'show --app-specific=' can only be used with explicit UUID input."
            ));
        }
        for (i, t) in GPT_PARTITION_TYPE_TABLE.iter().enumerate() {
            show_one(args, &mut table, t.name, t.uuid, i == 0)?;
        }
    }

    if let Some(mut table) = table {
        table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    }
    Ok(0)
}

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Args, Vec<String>)>> {
    let mut args = Args {
        mode: Mode::Id128,
        app: None,
        value: false,
        pager_flags: PagerFlags::empty(),
        legend: true,
        json_format_flags: FormatFlags::OFF,
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "j" => args.json_format_flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO,
            "pretty" => {
                args.mode = Mode::Pretty;
                args.value = false;
            }
            "value" => {
                args.value = true;
                if args.mode == Mode::Pretty {
                    args.mode = Mode::Id128;
                }
            }
            "app-specific" => {
                args.app = Some(id128_from_string_nonzero(opts.arg()).map_err(|e| match e {
                    Errno::ENXIO => {
                        log_error_errno_field!(e, "Application ID cannot be all zeros.")
                    }
                    _ => {
                        log_error_errno!(e, "Failed to parse \"{}\" as application ID", opts.arg())
                    }
                })?);
            }
            "uuid" => args.mode = Mode::Uuid,
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    if args.mode == Mode::Pretty && args.json_format_flags.enabled() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--pretty cannot be combined with --json=."
        ));
    }
    Ok(Some((args, opts.args())))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some((mut args, verb_args)) = parse_argv(argv)? else {
        return Ok(0);
    };
    CLI.dispatch_verb(&verb_args, &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
