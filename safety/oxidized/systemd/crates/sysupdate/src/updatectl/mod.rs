//! `src/sysupdate/updatectl.c`: the client of systemd-sysupdated.

mod client;
mod features;
mod list;
mod update;

use std::ffi::OsString;

use sd_basic::bus_label::bus_label_escape;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::terminal_util::columns_lines_cache_reset;
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_bus::bus_util::{BusTransport, bus_connect_transport, bus_log_connect_error};
use sd_bus::names::SD_BUS_ERROR_UNKNOWN_OBJECT;
use sd_bus::{Bus, BusResult, EncodeArgs, Error, Message, ObjectPath, RuntimeScope};
use sd_bus_shared::bus_locator::{
    BUS_SYSUPDATE_MGR, BusLocator, bus_call_method, bus_get_property_value,
};
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_shared::format_table::Table;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::log_setup;
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, NO_ASK_PASSWORD, NO_LEGEND, NO_PAGER, Opt, VERSION, option_long,
};
use sd_shared::pager::PagerFlags;
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;

use crate::sysupdate_util::SD_SYSUPDATE_OFFLINE;

use features::{verb_enable, verb_features};
use list::{verb_check, verb_list};
use update::{verb_update, verb_vacuum};

const SYSUPDATE_HOST_PATH: &str = "/org/freedesktop/sysupdate1/target/host";
const SYSUPDATE_TARGET_INTERFACE: &str = "org.freedesktop.sysupdate1.Target";

struct Arguments {
    pager_flags: PagerFlags,
    legend: bool,
    reboot: bool,
    offline: bool,
    now: bool,
    ask_password: bool,
    transport: BusTransport,
    host: Option<String>,
    /// Set before a verb runs.
    bus: Option<Bus>,
}

impl Arguments {
    fn bus(&self) -> Result<Bus> {
        self.bus.clone().ok_or(Errno::ENOTCONN)
    }

    /// The flags of the D-Bus methods.
    fn flags(&self) -> u64 {
        if self.offline {
            SD_SYSUPDATE_OFFLINE
        } else {
            0
        }
    }

    fn print_table(&self, t: &mut Table) -> Result {
        t.print_with_pager(FormatFlags::OFF, self.pager_flags, self.legend)
    }
}

fn target_locator(path: &str) -> BusLocator<'_> {
    BusLocator {
        destination: BUS_SYSUPDATE_MGR.destination,
        path,
        interface: SYSUPDATE_TARGET_INTERFACE,
    }
}

fn call_target<T: EncodeArgs>(
    bus: &Bus,
    target_path: &str,
    member: &str,
    args: &T,
) -> BusResult<Message> {
    bus_call_method(bus, &target_locator(target_path), member, args)
}

/// The version that is installed, which may be empty.
fn get_current_version(bus: &Bus, target_path: &str, target: &str) -> Result<String> {
    let reply = call_target(bus, target_path, "GetVersion", &())
        .map_err(|e| log_bus_error(&e, Some(target), "get current version"))?;
    reply.read().map_err(bus_log_parse_error)
}

fn get_target_path_property(bus: &Bus, target_path: &str, target: &str) -> Result<String> {
    bus_get_property_value(bus, &target_locator(target_path), "Path")
        .map_err(|e| log_bus_error(&e, Some(target), "get target bus path"))
}

/// What is on the command line, or else all targets there are.
fn ensure_targets(bus: &Bus, arguments: &[String]) -> Result<Vec<String>> {
    if !arguments.is_empty() {
        let mut targets = arguments.to_vec();
        sd_basic::strv::strv_uniq(&mut targets);
        return Ok(targets);
    }
    let reply = bus_call_method(bus, &BUS_SYSUPDATE_MGR, "ListTargets", &()).map_err(|e| {
        log_error_errno_field!(e, "Failed to call ListTargets: {}", e.bus_error_message());
        e.errno()
    })?;
    let targets: Vec<(&str, &str, ObjectPath)> = reply.read().map_err(bus_log_parse_error)?;
    Ok(targets
        .into_iter()
        .map(|(class, name, _)| match class {
            "host" => "host".to_string(),
            _ => format!("{class}:{name}"),
        })
        .collect())
}

/// Splits `TARGET[@VERSION]` into an object path and the version.
fn parse_target(target: &str) -> (String, Option<&str>) {
    let (id, version) = match target.rsplit_once('@') {
        Some((id, version)) => (id, Some(version)),
        None => (target, None),
    };
    let path = format!(
        "/org/freedesktop/sysupdate1/target/{}",
        bus_label_escape(id)
    );
    (path, version)
}

/// The same for all of them, whose version is empty if there is none.
fn parse_targets(targets: &[String], versions_allowed: bool) -> Result<Vec<(String, String)>> {
    if targets.is_empty() {
        return Err(log_error_synthetic!(Errno::ENOENT, "No targets found."));
    }
    targets
        .iter()
        .map(|target| {
            let (path, version) = parse_target(target);
            if version.is_some() && !versions_allowed {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Unexpected version specifier in target: {target}"
                ));
            }
            Ok((path, version.unwrap_or_default().to_string()))
        })
        .collect()
}

fn log_bus_error(e: &Error, target: Option<&str>, action: &str) -> Errno {
    match target {
        Some(target) if e.has_name(SD_BUS_ERROR_UNKNOWN_OBJECT) => {
            log_error_errno_field!(e, "Invalid target: {target}");
        }
        None if e.has_name(SD_BUS_ERROR_UNKNOWN_OBJECT) => {
            log_error_errno_field!(e, "Invalid target");
        }
        Some(target) => {
            log_error_errno_field!(
                e,
                "Failed to {action} for '{target}': {}",
                e.bus_error_message()
            );
        }
        None => {
            log_error_errno_field!(e, "Failed to {action}: {}", e.bus_error_message());
        }
    }
    e.errno()
}

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("reboot", "", "Reboot after updating to newer version"),
    option_long("offline", "", "Do not fetch metadata from the network"),
    option_long("now", "", "Download/delete resources immediately"),
    HOST,
    NO_PAGER,
    NO_LEGEND,
    NO_ASK_PASSWORD,
    INTROSPECT_CLI,
];

fn verb_help(_: &[String], _: usize, args: &mut Arguments) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

static CLI: Cli<Arguments> = Cli {
    items: &[
        command(CommandDescription {
            names: &["updatectl"],
            abstract_: "Manage system updates.",
            man_pages: &["updatectl(1)"],
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_list,
            "list",
            &["[TARGET[@VERSION]]"],
            VERB_ANY,
            2,
            VerbFlags::DEFAULT.union(VerbFlags::ONLINE_ONLY),
            "List available targets and versions",
        ),
        verb(
            verb_check,
            "check",
            &["[TARGET...]"],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::ONLINE_ONLY,
            "Check for updates",
        ),
        verb(
            verb_update,
            "update",
            &["[TARGET[@VERSION]...]"],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::ONLINE_ONLY,
            "Install updates",
        ),
        verb(
            verb_vacuum,
            "vacuum",
            &["[TARGET...]"],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::ONLINE_ONLY,
            "Clean up old updates",
        ),
        verb(
            verb_features,
            "features",
            &["[FEATURE]"],
            VERB_ANY,
            2,
            VerbFlags::ONLINE_ONLY,
            "List and inspect optional features on host OS",
        ),
        verb(
            verb_enable,
            "enable",
            &["FEATURE..."],
            2,
            VERB_ANY,
            VerbFlags::ONLINE_ONLY,
            "Enable optional feature on host OS",
        ),
        verb(
            verb_enable,
            "disable",
            &["FEATURE..."],
            2,
            VERB_ANY,
            VerbFlags::ONLINE_ONLY,
            "Disable optional feature on host OS",
        ),
        verb(
            verb_help,
            "help",
            &[],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::empty(),
            "",
        ),
    ],
    options: OPTIONS,
};

/// Returns the verb and its arguments, or `None` if there is nothing more to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Arguments) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "reboot" => args.reboot = true,
            "offline" => args.offline = true,
            "now" => args.now = true,
            "host" => {
                args.transport = BusTransport::Remote;
                args.host = Some(opts.arg().to_string());
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "no-ask-password" => args.ask_password = false,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!("every option in the table is handled"),
        }
    }
    Ok(Some(opts.args()))
}

pub fn run(argv: Vec<OsString>) -> Result<i32> {
    // SAFETY: we have a single thread, and the string is NUL-terminated.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
    log_setup();
    let handler: extern "C" fn(libc::c_int) = columns_lines_cache_reset;
    // SAFETY: the handler only touches an atomic variable.
    unsafe { libc::signal(libc::SIGWINCH, handler as libc::sighandler_t) };

    let mut args = Arguments {
        pager_flags: PagerFlags::empty(),
        legend: true,
        reboot: false,
        offline: false,
        now: false,
        ask_password: true,
        transport: BusTransport::Local,
        host: None,
        bus: None,
    };
    let Some(verb_args) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };

    let bus = bus_connect_transport(args.transport, args.host.as_deref(), RuntimeScope::System)
        .map_err(|e| bus_log_connect_error(e, args.transport, RuntimeScope::System))?;
    let _ = polkit_agent_open_if_enabled(args.transport == BusTransport::Local, args.ask_password);
    bus.set_allow_interactive_authorization(args.ask_password);
    args.bus = Some(bus);
    CLI.dispatch_verb(&verb_args, &mut args)
}

/// What several verbs log about [`ensure_targets`] in addition to the reason.
fn log_no_targets(e: Errno) -> Errno {
    log_error_errno!(e, "Failed to find targets")
}

fn log_bad_targets(e: Errno) -> Errno {
    log_error_errno!(e, "Failed to parse targets")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_have_an_optional_version() {
        assert_eq!(
            parse_target("host"),
            ("/org/freedesktop/sysupdate1/target/host".to_string(), None)
        );
        assert_eq!(
            parse_target("component:foo@1@2"),
            (
                "/org/freedesktop/sysupdate1/target/component_3afoo_401".to_string(),
                Some("2")
            )
        );
        let l = ["host".to_string(), "host@".to_string()];
        assert_eq!(parse_targets(&l, true).unwrap()[1].1, "");
        assert_eq!(parse_targets(&l, false), Err(Errno::EINVAL));
        assert_eq!(parse_targets(&[], true), Err(Errno::ENOENT));
    }
}
