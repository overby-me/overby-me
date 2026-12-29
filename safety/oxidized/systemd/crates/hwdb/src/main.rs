//! systemd-hwdb: `src/hwdb/hwdb.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::Result;
use sd_basic::config::UDEVLIBEXECDIR;
use sd_basic::const_concat;
use sd_basic::label_util::mac_init;
use sd_hwdb::hwdb_util::{hwdb_bypass, hwdb_query, hwdb_update};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb, verb_noarg,
};
use sd_varlink::json::FormatFlags;

#[derive(Default)]
struct Args {
    hwdb_bin_dir: Option<&'static str>,
    root: Option<String>,
    strict: bool,
}

const ITEMS: &[Item<Args>] = &[
    command(CommandDescription {
        names: &["systemd-hwdb"],
        abstract_: "Update or query the hardware database.",
        man_pages: &["systemd-hwdb(8)"],
        ..CommandDescription::EMPTY
    }),
    verb(
        verb_query,
        "query",
        &["MODALIAS"],
        2,
        2,
        VerbFlags::empty(),
        "Query database and print result",
    ),
    verb_noarg(verb_update, "update", "Update the hwdb database"),
    verb(
        verb_help,
        "help",
        &[],
        VERB_ANY,
        VERB_ANY,
        VerbFlags::empty(),
        "",
    ),
];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option(
        "s",
        "strict",
        "",
        "When updating, return non-zero exit value on any parsing error",
    ),
    option(
        "r",
        "root",
        "PATH",
        "Alternative root path in the filesystem",
    ),
    option_long(
        "usr",
        "",
        const_concat!("Generate in ", UDEVLIBEXECDIR, " instead of /etc/udev"),
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn verb_query(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    hwdb_query(&argv[1], args.root.as_deref())?;
    Ok(0)
}

fn verb_update(_argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    if !hwdb_bypass() {
        hwdb_update(args.root.as_deref(), args.hwdb_bin_dir, args.strict, false)?;
    }
    Ok(0)
}

fn verb_help(_argv: &[String], _data: usize, _args: &mut Args) -> Result<i32> {
    CLI.command_print_help(None)
}

#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those that are declared"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Args::default();
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None),
            "version" => {
                sd_shared::build::version();
                return Ok(0);
            }
            "strict" => args.strict = true,
            "root" => args.root = Some(opts.arg().to_string()),
            "usr" => args.hwdb_bin_dir = Some(UDEVLIBEXECDIR),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF),
            _ => unreachable!(),
        }
    }

    mac_init()?;
    CLI.dispatch_verb(&opts.args(), &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
