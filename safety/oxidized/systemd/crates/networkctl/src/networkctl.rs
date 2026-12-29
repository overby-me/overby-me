//! networkctl: `src/network/networkctl*.c`

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

mod bond_util;
mod bridge_util;
mod geneve_util;
mod ipvlan_util;
mod local_addresses;
mod macvlan_util;
mod networkctl_address_label;
mod networkctl_config_file;
mod networkctl_description;
mod networkctl_dhcp_lease;
mod networkctl_dump_util;
mod networkctl_journal;
mod networkctl_link_info;
mod networkctl_link_info_json;
mod networkctl_list;
mod networkctl_lldp;
mod networkctl_misc;
mod networkctl_status_link;
mod networkctl_status_system;
mod networkctl_util;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::parse_util::safe_atou;
use sd_basic::path_util::filename_is_valid;
use sd_basic::{Errno, Result, log_error_errno};
use sd_journal::logs_show::journal_browse_prepare;
use sd_shared::build::version;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, NO_ASK_PASSWORD, NO_LEGEND, NO_PAGER, Opt, VERSION, option,
    option_long,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::parse_argument::parse_json_argument;
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;

use networkctl_address_label::verb_list_address_labels;
use networkctl_config_file::{verb_cat, verb_edit, verb_mask, verb_unmask};
use networkctl_dhcp_lease::verb_dhcp_lease;
use networkctl_list::verb_list_links;
use networkctl_lldp::verb_link_lldp_status;
use networkctl_misc::{
    verb_link_delete, verb_link_varlink_simple_method, verb_persistent_storage, verb_reload,
};
use networkctl_status_link::verb_link_status;

struct Context {
    pager_flags: PagerFlags,
    legend: bool,
    no_reload: bool,
    no_reconfigure: bool,
    all: bool,
    stats: bool,
    full: bool,
    runtime: bool,
    stdin: bool,
    lines: u32,
    drop_in: Option<String>,
    json_format_flags: FormatFlags,
    ask_password: bool,
}

impl Default for Context {
    fn default() -> Self {
        Self {
            pager_flags: PagerFlags::empty(),
            legend: true,
            no_reload: false,
            no_reconfigure: false,
            all: false,
            stats: false,
            full: false,
            runtime: false,
            stdin: false,
            lines: 10,
            drop_in: None,
            json_format_flags: FormatFlags::OFF,
            ask_password: true,
        }
    }
}

impl Context {
    fn pager_open(&self) {
        pager_open(self.pager_flags);
    }
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();
const ONLINE: VerbFlags = VerbFlags::ONLINE_ONLY;
const PATTERNS: &[&str] = &["[PATTERN...]"];
const DEVICES: &[&str] = &["DEVICES..."];
const FILES: &[&str] = &["FILES..."];

static CLI: Cli<Context> = Cli {
    items: &[
        command(CommandDescription {
            names: &["networkctl"],
            abstract_: "Query and control the networking subsystem.",
            man_pages: &["networkctl(1)"],
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_list_links,
            "list",
            PATTERNS,
            VERB_ANY,
            VERB_ANY,
            VerbFlags::DEFAULT.union(ONLINE),
            "List links",
        ),
        verb(
            verb_link_status,
            "status",
            PATTERNS,
            VERB_ANY,
            VERB_ANY,
            ONLINE,
            "Show link status",
        ),
        verb(
            verb_dhcp_lease,
            "dhcp-lease",
            &["INTERFACE [CODE[:FORMAT]...]"],
            2,
            VERB_ANY,
            ONLINE,
            "Show DHCP lease",
        ),
        verb(
            verb_link_lldp_status,
            "lldp",
            PATTERNS,
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Show LLDP neighbors",
        ),
        verb(
            verb_list_address_labels,
            "label",
            &[],
            1,
            1,
            NO_FLAGS,
            "Show current address label entries in the kernel",
        ),
        verb(
            verb_link_delete,
            "delete",
            DEVICES,
            2,
            VERB_ANY,
            NO_FLAGS,
            "Delete virtual netdevs",
        ),
        verb(
            verb_link_varlink_simple_method,
            "up",
            DEVICES,
            2,
            VERB_ANY,
            NO_FLAGS,
            "Bring devices up",
        ),
        verb(
            verb_link_varlink_simple_method,
            "down",
            DEVICES,
            2,
            VERB_ANY,
            NO_FLAGS,
            "Bring devices down",
        ),
        verb(
            verb_link_varlink_simple_method,
            "renew",
            DEVICES,
            2,
            VERB_ANY,
            ONLINE,
            "Renew dynamic configurations",
        ),
        verb(
            verb_link_varlink_simple_method,
            "forcerenew",
            DEVICES,
            2,
            VERB_ANY,
            ONLINE,
            "Trigger DHCP reconfiguration of all connected clients",
        ),
        verb(
            verb_link_varlink_simple_method,
            "reconfigure",
            DEVICES,
            2,
            VERB_ANY,
            ONLINE,
            "Reconfigure interfaces",
        ),
        verb(
            verb_reload,
            "reload",
            &[],
            1,
            1,
            ONLINE,
            "Reload .network and .netdev files",
        ),
        verb(
            verb_edit,
            "edit",
            &["FILES|DEVICES..."],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Edit network configuration files",
        ),
        verb(
            verb_cat,
            "cat",
            &["[FILES|DEVICES...]"],
            1,
            VERB_ANY,
            NO_FLAGS,
            "Show network configuration files",
        ),
        verb(
            verb_mask,
            "mask",
            FILES,
            2,
            VERB_ANY,
            NO_FLAGS,
            "Mask network configuration files",
        ),
        verb(
            verb_unmask,
            "unmask",
            FILES,
            2,
            VERB_ANY,
            NO_FLAGS,
            "Unmask network configuration files",
        ),
        verb(
            verb_persistent_storage,
            "persistent-storage",
            &["BOOL"],
            2,
            2,
            NO_FLAGS,
            "Notify systemd-networkd if persistent storage is ready",
        ),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
    ],
    options: OPTIONS,
};

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    NO_LEGEND,
    NO_ASK_PASSWORD,
    option("a", "all", "", "Show status for all links"),
    option("s", "stats", "", "Show detailed link statistics"),
    option("l", "full", "", "Do not ellipsize output"),
    option("n", "lines", "INTEGER", "Number of journal entries to show"),
    JSON,
    option_long(
        "no-reload",
        "",
        "Do not reload systemd-networkd or systemd-udevd after editing network config",
    ),
    option_long(
        "no-reconfigure",
        "",
        "Only reload config files, do not reconfigure network interfaces",
    ),
    option_long(
        "drop-in",
        "NAME",
        "Edit specified drop-in instead of main config file",
    ),
    option_long("runtime", "", "Edit runtime config files"),
    option_long("stdin", "", "Read new contents of edited file from stdin"),
    INTROSPECT_CLI,
];

fn verb_help(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    CLI.command_print_help(Some(c.pager_flags))
}

fn parse_drop_in(arg: &str) -> Result<String> {
    if arg.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Empty drop-in file name."
        ));
    }
    let name = if arg.ends_with(".conf") {
        arg.to_owned()
    } else {
        format!("{arg}.conf")
    };
    if !filename_is_valid(&name) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid drop-in file name '{name}'."
        ));
    }
    Ok(name)
}

/// None if an option was all there was to do.
#[expect(
    clippy::unreachable,
    reason = "the parser only returns options from the table, upstream asserts it as well"
)]
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Context, Vec<String>)>> {
    let mut c = Context::default();
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => return CLI.command_print_help(Some(c.pager_flags)).map(|_| None),
            "version" => {
                version();
                return Ok(None);
            }
            "no-pager" => c.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => c.legend = false,
            "no-ask-password" => c.ask_password = false,
            "all" => c.all = true,
            "stats" => c.stats = true,
            "full" => c.full = true,
            "lines" => {
                c.lines = safe_atou(opts.arg()).map_err(|e| {
                    log_error_errno!(e, "Failed to parse --lines value '{}'", opts.arg())
                })?;
            }
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => c.json_format_flags = flags,
                None => return Ok(None),
            },
            "no-reload" => c.no_reload = true,
            "no-reconfigure" => c.no_reconfigure = true,
            "drop-in" => c.drop_in = Some(parse_drop_in(opts.arg())?),
            "runtime" => c.runtime = true,
            "stdin" => c.stdin = true,
            "introspect-cli" => return CLI.introspect_cli(c.json_format_flags).map(|_| None),
            _ => unreachable!(),
        }
    }
    Ok(Some((c, opts.args())))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let Some((mut c, args)) = parse_argv(argv)? else {
        return Ok(0);
    };
    journal_browse_prepare();
    CLI.dispatch_verb(&args, &mut c)
}

fn main() -> ExitCode {
    main_function(run)
}
