//! systemd-networkd-wait-online: `src/network/wait-online/*.c`

sd_basic::link_shared_library!();

mod wait_online_link;
mod wait_online_manager;

use std::ffi::OsString;
use std::process::ExitCode;

use indexmap::IndexMap;
use indexmap::map::Entry;
use libsystemd_network::network_util::{
    AddressFamily, LinkOperationalStateRange, parse_operational_state_range,
};
use nix::sys::stat::{Mode, umask};
use sd_basic::daemon_util::{NotifyOnDrop, notify_start};
use sd_basic::log::{LOG_ERR, log_set_max_level};
use sd_basic::socket_util::ifname_valid;
use sd_basic::time::{USEC_PER_SEC, Usec, parse_sec};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_daemon_shared::daemon::event_loop;
use sd_shared::build::version;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::parse_argument::parse_boolean_argument;
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::json::FormatFlags;

use wait_online_manager::{Manager, manager_configured};

/// What to wait for.
struct Args {
    quiet: bool,
    timeout: Usec,
    /// By name. Without a range that for all links counts.
    interfaces: IndexMap<String, Option<LinkOperationalStateRange>>,
    ignore: Vec<String>,
    required_operstate: Option<LinkOperationalStateRange>,
    required_family: AddressFamily,
    any: bool,
    requires_dns: bool,
}

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-networkd-wait-online"],
        abstract_: "Block until network is configured.",
        man_pages: &["systemd-networkd-wait-online.service(8)"],
        ..CommandDescription::EMPTY
    })],
    options: OPTIONS,
};

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option("q", "quiet", "", "Do not show status information"),
    option(
        "i",
        "interface",
        "IFNAME[:MIN[:MAX]]",
        "Block until at least these interfaces have appeared, in the operational state between MIN and MAX",
    ),
    option_long(
        "ignore",
        "IFNAME",
        "Don't take these interfaces into account",
    ),
    option(
        "o",
        "operational-state",
        "MIN[:MAX]",
        "Require operational state between MIN and MAX",
    ),
    option("4", "ipv4", "", "Require at least one IPv4 address"),
    option("6", "ipv6", "", "Require at least one IPv6 address"),
    option_long(
        "any",
        "",
        "Wait until at least one of the interfaces is online",
    ),
    option_long(
        "timeout",
        "SECS",
        "Maximum time to wait for network connectivity",
    ),
    option_long(
        "dns",
        "BOOL",
        "Require at least one DNS server to be accessible",
    )
    .optional_arg(),
    INTROSPECT_CLI,
];

impl Args {
    fn parse_interface_with_operstate_range(&mut self, s: &str) -> Result {
        let (ifname, range) = match s.split_once(':') {
            Some((ifname, range)) => {
                let range = parse_operational_state_range(range).inspect_err(|e| {
                    log_error_errno_field!(e, "Invalid operational state range: {range}");
                })?;
                (ifname, Some(range))
            }
            None => (s, None),
        };
        if !ifname_valid(ifname) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Invalid interface name: {ifname}"
            ));
        }
        match self.interfaces.entry(ifname.into()) {
            Entry::Occupied(_) => Err(log_error_errno!(
                Errno::EEXIST,
                "Failed to store interface name"
            )),
            Entry::Vacant(e) => {
                e.insert(range);
                Ok(())
            }
        }
    }
}

/// None if an option was all there was to do.
#[expect(
    clippy::unreachable,
    reason = "the parser only returns options from the table, upstream asserts it as well"
)]
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut a = Args {
        quiet: false,
        timeout: 120 * USEC_PER_SEC,
        interfaces: IndexMap::new(),
        ignore: Vec::new(),
        required_operstate: None,
        required_family: AddressFamily::NO,
        any: false,
        requires_dns: false,
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                version();
                return Ok(None);
            }
            "quiet" => a.quiet = true,
            "interface" => a.parse_interface_with_operstate_range(opts.arg())?,
            "ignore" => a.ignore.push(opts.arg().into()),
            "operational-state" => {
                let range = parse_operational_state_range(opts.arg()).inspect_err(|e| {
                    log_error_errno_field!(e, "Invalid operational state range '{}'", opts.arg());
                })?;
                a.required_operstate = Some(range);
            }
            "ipv4" => a.required_family |= AddressFamily::IPV4,
            "ipv6" => a.required_family |= AddressFamily::IPV6,
            "any" => a.any = true,
            "timeout" => a.timeout = parse_sec(opts.arg())?,
            "dns" => a.requires_dns = parse_boolean_argument("--dns", opts.optional_arg())?,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            _ => unreachable!(),
        }
    }
    Ok(Some(a))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    if args.quiet {
        log_set_max_level(LOG_ERR);
    }

    const SUCCESS: &str = "STATUS=All interfaces configured...";
    let mut m = Manager::new(args).map_err(|e| log_error_errno!(e, "Could not create manager"))?;
    if manager_configured(&m) {
        drop(NotifyOnDrop(SUCCESS));
        return Ok(0);
    }

    let mut notify_message = notify_start(
        "READY=1\nSTATUS=Waiting for network connections...",
        "STATUS=Failed to wait for network connectivity...",
    );
    match event_loop(&mut m) {
        Err(Errno::ETIMEDOUT) => {
            return Err(log_error_errno_field!(
                Errno::ETIMEDOUT,
                "Timeout occurred while waiting for network connectivity."
            ));
        }
        r => r.map_err(|e| log_error_errno!(e, "Event loop failed"))?,
    };
    notify_message.0 = SUCCESS;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
