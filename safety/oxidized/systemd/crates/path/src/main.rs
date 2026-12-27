//! systemd-path: `src/path/path-tool.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::sd_path::{SdPath, sd_path_lookup};
use sd_basic::{Errno, Result, log_error_errno, log_full_errno};
use sd_shared::ansi_color::{ansi_highlight, ansi_normal};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, NO_PAGER, Opt, VERSION, option_long};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

struct Args {
    suffix: Option<String>,
    pager_flags: PagerFlags,
    names: Vec<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-path"],
    abstract_: "Show system and user paths.",
    argspec: &["[NAME…]"],
    man_pages: &["systemd-path(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("suffix", "SUFFIX", "Suffix to append to paths"),
    NO_PAGER,
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// The first error is the result, but does not keep the rest from being shown.
fn list_paths(args: &Args) -> Result {
    pager_open(args.pager_flags);

    let mut paths = SdPath::ALL.to_vec();
    paths.sort_by_key(|p| p.as_str());

    let mut ret = Ok(());
    for path in paths {
        match sd_path_lookup(path, args.suffix.as_deref()) {
            Ok(p) => println!("{}{path}:{} {p}", ansi_highlight(), ansi_normal()),
            Err(e) => {
                // Not every path exists for everybody.
                let level = if e == Errno::ENXIO {
                    LOG_DEBUG
                } else {
                    LOG_ERR
                };
                log_full_errno!(level, e, "Failed to query {path}, proceeding");
                if e != Errno::ENXIO {
                    ret = ret.and(Err(e));
                }
            }
        }
    }
    ret
}

fn print_path(args: &Args, name: &str) -> Result {
    let path = SdPath::from_string(name)
        .ok_or_else(|| log_error_synthetic!(Errno::EOPNOTSUPP, "Path {name} not known."))?;
    let p = sd_path_lookup(path, args.suffix.as_deref())
        .map_err(|e| log_error_errno!(e, "Failed to query {name}"))?;
    println!("{p}");
    Ok(())
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        suffix: None,
        pager_flags: PagerFlags::empty(),
        names: Vec::new(),
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "suffix" => args.suffix = Some(opts.arg().to_string()),
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.names = opts.args();
    Ok(Some(args))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    if args.names.is_empty() {
        list_paths(&args)?;
    } else {
        let results: Vec<_> = args.names.iter().map(|n| print_path(&args, n)).collect();
        results.into_iter().collect::<Result>()?;
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
