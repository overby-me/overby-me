//! systemd-cgls: `src/cgls/cgls.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use sd_basic::cgroup_util::cg_split_spec;
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{path_join, path_simplify, path_startswith, safe_getcwd};
use sd_basic::stdio::stdout;
use sd_basic::unit_name::{UnitNameMangle, unit_name_mangle};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, log_warning};
use sd_bus::bus_util::{BusTransport, bus_connect_transport_systemd, bus_log_connect_error};
use sd_bus::{Bus, RuntimeScope};
use sd_bus_shared::cgroup_show::{
    cgroup_show_flags, show_cgroup, show_cgroup_get_path_and_warn,
    show_cgroup_get_unit_path_and_warn,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, MACHINE, NO_PAGER, Opt, OptionParserMode, POSITIONAL, VERSION, option,
    option_long, option_positional, option_short,
};
use sd_shared::output_mode::OutputFlags;
use sd_shared::pager::{PagerFlags, pager_have, pager_open};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const CGROUP_FS: &str = "/sys/fs/cgroup";

struct Args {
    pager_flags: PagerFlags,
    output_flags: OutputFlags,
    /// Whose units the names are, None if they are control groups.
    show_unit: Option<RuntimeScope>,
    names: Vec<String>,
    full: Option<bool>,
    machine: Option<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-cgls"],
    abstract_: "Recursively show control group contents.",
    argspec: &["[CGROUP…]", "--unit|--user-unit UNIT…"],
    man_pages: &["systemd-cgls(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    option("a", "all", "", "Show all groups, including empty"),
    option(
        "u",
        "unit",
        "UNIT",
        "Show the subtrees of specified system units",
    )
    .optional_arg(),
    option_long(
        "user-unit",
        "UNIT",
        "Show the subtrees of specified user units",
    )
    .optional_arg(),
    option_long("xattr", "BOOL", "Show cgroup extended attributes").optional_arg(),
    option_short("x", "", "Same as --xattr=true"),
    option_long("cgroup-id", "BOOL", "Show cgroup ID").optional_arg(),
    option_short("c", "", "Same as --cgroup-id=true"),
    option("l", "full", "", "Do not ellipsize output"),
    option_short("k", "", "Include kernel threads in output"),
    MACHINE,
    option_positional(),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        pager_flags: PagerFlags::empty(),
        output_flags: OutputFlags::empty(),
        show_unit: None,
        names: Vec::new(),
        full: None,
        machine: None,
    };
    let invalid = |message: &str| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));

    let mut opts = CLI
        .option_parser(argv)
        .mode(OptionParserMode::ReturnPositionalArgs);
    while let Some(c) = opts.option_parse()? {
        let flag = |name: &str| match opts.optional_arg() {
            None => Ok(true),
            Some(s) => parse_boolean(s)
                .map_err(|e| log_error_errno_field!(e, "Failed to parse --{name}= value: {s}")),
        };
        match c {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "all" => args.output_flags |= OutputFlags::SHOW_ALL,
            "unit" => {
                if args.show_unit == Some(RuntimeScope::User) {
                    return invalid("Cannot combine --unit with --user-unit.");
                }
                args.show_unit = Some(RuntimeScope::System);
                args.names.extend(opts.optional_arg().map(Into::into));
            }
            "user-unit" => {
                if args.show_unit == Some(RuntimeScope::System) {
                    return invalid("Cannot combine --user-unit with --unit.");
                }
                args.show_unit = Some(RuntimeScope::User);
                args.names.extend(opts.optional_arg().map(Into::into));
            }
            "xattr" | "x" => args
                .output_flags
                .set(OutputFlags::CGROUP_XATTRS, flag("xattr")?),
            "cgroup-id" | "c" => args
                .output_flags
                .set(OutputFlags::CGROUP_ID, flag("cgroup-id")?),
            "full" => args.full = Some(true),
            "k" => args.output_flags |= OutputFlags::KERNEL_THREADS,
            "machine" => args.machine = Some(opts.arg().into()),
            POSITIONAL => args.names.push(opts.arg().into()),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    if args.machine.is_some() && args.show_unit.is_some() {
        return invalid("Cannot combine --unit or --user-unit with --machine=.");
    }
    Ok(Some(args))
}

fn show(args: &Args, path: &str) -> Result {
    show_cgroup(
        &mut stdout(),
        path,
        None,
        None,
        cgroup_show_flags(args.output_flags),
    )
}

/// Before any message on standard error about what follows.
fn print_heading(what: &str, path: &str) {
    println!("{what} {path}:");
    let _ = stdout().flush();
}

fn show_cg_info(path: &str) {
    print_heading("CGroup", if path.is_empty() { "/" } else { path });
}

fn list_error(e: Errno) -> Errno {
    log_error_errno!(e, "Failed to list cgroup tree")
}

fn show_unit(
    args: &Args,
    bus: &mut Option<Bus>,
    scope: RuntimeScope,
    name: &str,
) -> Result<Result> {
    let unit_name = unit_name_mangle(name, UnitNameMangle::WARN)
        .map_err(|e| log_error_errno!(e, "Failed to mangle unit name"))?;
    let bus = match bus {
        Some(bus) => bus,
        None => {
            let new = bus_connect_transport_systemd(BusTransport::Local, None, scope)
                .map_err(|e| bus_log_connect_error(e, BusTransport::Local, scope))?;
            bus.insert(new)
        }
    };
    let cgroup = match show_cgroup_get_unit_path_and_warn(bus, &unit_name) {
        Ok(cgroup) => cgroup,
        Err(e) => return Ok(Err(e)),
    };
    if cgroup.is_empty() {
        log_warning!("Unit {unit_name} not found.");
        return Ok(Err(Errno::ENOENT));
    }
    print_heading("Unit", &format!("{unit_name} ({cgroup})"));
    Ok(show(args, &cgroup))
}

fn show_name(args: &Args, root: &mut Option<String>, name: &str) -> Result<Result> {
    if let Some(path) = path_startswith(name, CGROUP_FS) {
        print_heading("Directory", name);
        return Ok(show(args, &format!("/{path}")));
    }

    let root = match root {
        Some(root) => root,
        None => root.insert(
            show_cgroup_get_path_and_warn(args.machine.as_deref(), None).map_err(list_error)?,
        ),
    };
    let (c, p) = match cg_split_spec(name) {
        Ok(parts) => parts,
        Err(e) => {
            log_error_errno!(e, "Failed to split argument {name}");
            return Ok(Err(e));
        }
    };
    if let Some(c) = c.filter(|c| c != "_systemd") {
        log_warning!("Legacy cgroup v1 controller '{c}' was specified, ignoring.");
    }
    let path = match p {
        Some(p) => path_simplify(&path_join(&[root, &p])),
        None => root.clone(),
    };
    show_cg_info(&path);
    Ok(show(args, &path))
}

/// The last result counts, unless an earlier one is an error.
fn show_names(args: &Args) -> Result {
    let mut bus = None;
    let mut root = None;
    let mut r = Ok(());
    for name in &args.names {
        let q = match args.show_unit {
            Some(scope) => show_unit(args, &mut bus, scope, name)?,
            None => show_name(args, &mut root, name)?,
        };
        r = r.and(q);
    }
    if let Some(bus) = bus {
        bus.flush_close();
    }
    r.map_err(list_error)
}

fn show_root(args: &Args) -> Result {
    if args.machine.is_none() {
        let cwd = safe_getcwd()
            .map_err(|e| log_error_errno!(e, "Cannot determine current working directory"))?;
        if let Some(path) = path_startswith(&cwd, CGROUP_FS) {
            print_heading("Working directory", &cwd);
            return show(args, &format!("/{path}")).map_err(list_error);
        }
    }
    let root = show_cgroup_get_path_and_warn(args.machine.as_deref(), None).map_err(list_error)?;
    show_cg_info(&root);
    println!("-.slice");
    show(args, &root).map_err(list_error)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(mut args) = parse_argv(argv)? else {
        return Ok(0);
    };

    pager_open(args.pager_flags);
    if args.full.unwrap_or_else(pager_have) {
        args.output_flags |= OutputFlags::FULL_WIDTH;
    }
    if args.names.is_empty() {
        show_root(&args)
    } else {
        show_names(&args)
    }
    .map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
