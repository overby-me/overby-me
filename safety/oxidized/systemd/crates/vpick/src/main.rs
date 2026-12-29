//! systemd-vpick: `src/vpick/vpick-tool.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use nix::fcntl::AT_FDCWD;
use sd_basic::architecture::{
    ARCHITECTURE_SECONDARY, Architecture, native_architecture, uname_architecture,
};
use sd_basic::dirent_util::mode_to_dirent_type;
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{filename_part_is_valid, path_extract_filename, path_make_absolute_cwd};
use sd_basic::stat_util::{inode_type_from_string, inode_type_to_string};
use sd_basic::string_util::{VersionFlags, version_is_valid};
use sd_basic::vpick::{PickFilter, PickFlags, PickResult, path_pick};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, string_table};
use sd_shared::format_table::{Cell, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, OptionFlags, VERSION, option, option_group, option_long,
    option_short,
};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

string_table! {
    enum Print {
        Path = "path",
        Filename = "filename",
        Version = "version",
        Type = "type",
        Architecture = "architecture",
        Tries = "tries",
        All = "all",
    }
}

struct Args {
    basename: Option<String>,
    version: Option<String>,
    architecture: Option<Architecture>,
    suffix: Option<String>,
    type_mask: u32,
    print: Print,
    flags: PickFlags,
    paths: Vec<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-vpick"],
    abstract_: "Pick entry from versioned directory.",
    argspec: &["PATH…"],
    man_pages: &["systemd-vpick(1)"],
    ..CommandDescription::EMPTY
})];

const fn print_entry(what: &'static str, help: &'static str) -> Opt {
    option_long("print", what, help).flags(OptionFlags::HELP_ENTRY)
}

const OPTIONS: &[Opt] = &[
    option_group("Lookup Keys"),
    option("B", "basename", "BASENAME", "Look for specified basename"),
    option_short("V", "VERSION", "Look for specified version"),
    option_short("A", "ARCH", "Look for specified architecture"),
    option("S", "suffix", "SUFFIX", "Look for specified suffix"),
    option("t", "type", "TYPE", "Look for specified inode type"),
    option_group("Output"),
    HELP,
    VERSION,
    option("p", "print", "WHAT", "Print selected WHAT rather than path"),
    print_entry("filename", "... print selected filename"),
    print_entry("version", "... print selected version"),
    print_entry("type", "... print selected inode type"),
    print_entry("arch", "... print selected architecture"),
    print_entry("tries", "... print selected tries left/tries done"),
    print_entry("all", "... print all of the above"),
    option_long("resolve", "BOOL", "Canonicalize the result path"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn parse_architecture(s: &str) -> Result<Option<Architecture>> {
    match s {
        "native" => Ok(Some(native_architecture())),
        "secondary" => ARCHITECTURE_SECONDARY.map(Some).ok_or_else(|| {
            log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Local architecture has no secondary architecture."
            )
        }),
        "uname" => Ok(Some(uname_architecture())),
        "auto" => Ok(None),
        s => Architecture::from_string(s)
            .map(Some)
            .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Unknown architecture: {s}")),
    }
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        basename: None,
        version: None,
        architecture: None,
        suffix: None,
        type_mask: 0,
        print: Print::Path,
        flags: PickFlags::ARCHITECTURE | PickFlags::TRIES,
        paths: Vec::new(),
    };
    let valid = |what: &str, s: &str, valid: bool| {
        if valid {
            Ok(Some(s.to_owned()))
        } else {
            Err(log_error_synthetic!(
                Errno::EINVAL,
                "Invalid {what} string: {s}"
            ))
        }
    };

    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "basename" => args.basename = valid(c, opts.arg(), filename_part_is_valid(opts.arg()))?,
            "V" => {
                let v = opts.arg();
                args.version = valid("version", v, version_is_valid(v, VersionFlags::empty()))?;
            }
            "A" => args.architecture = parse_architecture(opts.arg())?,
            "suffix" => args.suffix = valid(c, opts.arg(), filename_part_is_valid(opts.arg()))?,
            "type" => match opts.arg() {
                "" => args.type_mask = 0,
                s => {
                    let m = inode_type_from_string(s).ok_or_else(|| {
                        log_error_errno_field!(Errno::EPERM, "Unknown inode type: {s}")
                    })?;
                    args.type_mask |= 1 << mode_to_dirent_type(m);
                }
            },
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "print" => {
                args.print = match opts.arg() {
                    "arch" => Print::Architecture,
                    s => Print::from_string(s).ok_or_else(|| {
                        log_error_errno_field!(Errno::EINVAL, "Unknown --print= argument: {s}")
                    })?,
                }
            }
            "resolve" => {
                let resolve = parse_boolean(opts.arg())
                    .map_err(|e| log_error_errno!(e, "Failed to parse --resolve= value"))?;
                args.flags.set(PickFlags::RESOLVE, resolve);
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.paths = opts.args();
    Ok(Some(args))
}

fn print_all(result: &PickResult) -> Result {
    let mut t = Table::new_vertical();
    t.set_ersatz_string(TableErsatz::Na);
    t.add_many([
        Cell::field("Path"),
        Cell::path(&result.path),
        Cell::field("Version"),
        Cell::opt_string(result.version.as_deref()),
        Cell::field("Type"),
        Cell::opt_string(inode_type_to_string(result.st.st_mode)),
        Cell::field("Architecture"),
        Cell::opt_string(result.architecture.map(Architecture::as_str)),
    ]);
    if result.tries_left != u32::MAX {
        t.add_many([
            Cell::field("Tries left"),
            Cell::uint(result.tries_left),
            Cell::field("Tries done"),
            Cell::uint(result.tries_done),
        ]);
    }
    t.print_or_warn()
}

fn print_result(print: Print, result: &PickResult) -> Result {
    let missing =
        |what: &str| log_error_synthetic!(Errno::EINVAL, "No {what} information discovered.");
    match print {
        Print::Path => {
            let is_dir = result.st.st_mode & libc::S_IFMT == libc::S_IFDIR;
            let slash = if is_dir && !result.path.ends_with('/') {
                "/"
            } else {
                ""
            };
            println!("{}{slash}", result.path);
        }
        Print::Filename => {
            let fname = path_extract_filename(&result.path).map_err(|e| {
                log_error_errno!(e, "Failed to extract filename from path '{}'", result.path)
            })?;
            println!("{fname}");
        }
        Print::Version => {
            println!(
                "{}",
                result
                    .version
                    .as_deref()
                    .ok_or_else(|| missing("version"))?
            );
        }
        Print::Type => {
            println!(
                "{}",
                inode_type_to_string(result.st.st_mode).ok_or_else(|| missing("inode type"))?
            );
        }
        Print::Architecture => {
            println!(
                "{}",
                result
                    .architecture
                    .ok_or_else(|| missing("architecture"))?
                    .as_str()
            );
        }
        Print::Tries if result.tries_left == u32::MAX => {
            return Err(missing("tries left/tries done"));
        }
        Print::Tries => println!("+{}-{}", result.tries_left, result.tries_done),
        Print::All => print_all(result)?,
    }
    Ok(())
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    if args.paths.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Path to resolve must be specified."
        ));
    }

    let filter = PickFilter {
        type_mask: args.type_mask,
        basename: args.basename.as_deref(),
        version: args.version.as_deref(),
        architecture: args.architecture,
        suffix: args.suffix.as_deref(),
    };
    for i in &args.paths {
        let p = path_make_absolute_cwd(i)
            .map_err(|e| log_error_errno!(e, "Failed to make path '{i}' absolute"))?;
        let result = path_pick(None, AT_FDCWD, AT_FDCWD, &p, &[filter], args.flags)
            .map_err(|e| log_error_errno!(e, "Failed to pick version for '{p}'"))?
            .ok_or_else(|| {
                log_error_synthetic!(Errno::ENOENT, "No matching version for '{p}' found.")
            })?;
        print_result(args.print, &result)?;
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
