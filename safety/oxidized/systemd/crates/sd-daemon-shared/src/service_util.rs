//! `src/shared/service-util.c`: the command line of a daemon, which takes no arguments.

use std::ffi::OsString;

use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::{Errno, Result};
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, VERSION, option_group, option_long, option_namespace,
};
use sd_shared::verbs::{Cli, CommandDescription, Item};
use sd_varlink::json::FormatFlags;

use crate::bus_object::{BusObjectImplementation, bus_introspect_implementations};

/// For [`Cli::options`].
pub const SERVICE_OPTIONS: &[Opt] = &[
    option_namespace("service"),
    option_group("Options"),
    HELP,
    VERSION,
    INTROSPECT_CLI,
    option_group("Bus introspection"),
    option_long(
        "bus-introspect",
        "PATH",
        "Write D-Bus XML introspection data",
    ),
    option_group("Runtime scope"),
    option_long("system", "", "Start service in system mode"),
    option_long("user", "", "Start service in user mode"),
];

/// Which of the options a daemon has.
pub const OPTION_GROUPS: &[&str] = &["Options"];
pub const OPTION_GROUPS_BUS: &[&str] = &["Options", "Bus introspection"];
pub const OPTION_GROUPS_SCOPE: &[&str] = &["Options", "Runtime scope"];
pub const OPTION_GROUPS_BUS_SCOPE: &[&str] = &["Options", "Bus introspection", "Runtime scope"];

/// The command of a daemon, for [`service_cli`].
pub const fn service_command(
    names: &'static [&'static str],
    abstract_: &'static str,
    man_pages: &'static [&'static str],
    option_groups: &'static [&'static str],
) -> Item<()> {
    Item::Command(CommandDescription {
        names,
        abstract_,
        man_pages,
        option_namespace: Some("service"),
        option_groups: Some(option_groups),
        ..CommandDescription::EMPTY
    })
}

pub const fn service_cli(items: &'static [Item<()>]) -> Cli<()> {
    Cli {
        items,
        options: SERVICE_OPTIONS,
    }
}

/// False if there is nothing left to do.
pub fn service_parse_argv<M, O: Clone>(
    cli: &'static Cli<()>,
    bus_objects: &'static [BusObjectImplementation<M, O>],
    mut runtime_scope: Option<&mut RuntimeScope>,
    argv: Vec<OsString>,
) -> Result<bool> {
    let groups = cli.find_command(None).and_then(|c| c.option_groups);
    let mut opts = cli
        .option_parser(argv)
        .namespace("service")
        .option_groups(groups);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return cli.command_print_help(None).map(|_| false),
            "version" => {
                sd_shared::build::version();
                return Ok(false);
            }
            "introspect-cli" => return cli.introspect_cli(FormatFlags::OFF).map(|_| false),
            "bus-introspect" => {
                print!(
                    "{}",
                    bus_introspect_implementations(opts.arg(), bus_objects)?
                );
                return Ok(false);
            }
            scope => {
                if let Some(s) = &mut runtime_scope {
                    **s = if scope == "user" {
                        RuntimeScope::User
                    } else {
                        RuntimeScope::System
                    };
                }
            }
        }
    }
    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program takes no arguments."
        ));
    }
    Ok(true)
}
