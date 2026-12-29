//! systemd-network-generator: `src/network/generator/network-generator-main.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

mod network_generator;

use std::ffi::OsString;
use std::fmt::Display;
use std::io::Write;
use std::process::ExitCode;

use nix::sys::stat::{Mode, umask};
use sd_basic::creds_util::{PickUpCredential, pick_up_credentials};
use sd_basic::ether_addr_util::hw_addr_is_null;
use sd_basic::fs_util::conservative_rename;
use sd_basic::mkdir::mkdir_p;
use sd_basic::path_util::path_join;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_parse};
use sd_basic::{Result, log_error_errno, log_warning_errno};
use sd_shared::generator::generator_open_temporary_unit_file;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

use network_generator::Context;

const NETWORK_UNIT_DIRECTORY: &str = "/run/systemd/network/";
const NETWORKD_CONF_DROPIN_DIRECTORY: &str = "/run/systemd/networkd.conf.d/";

#[derive(Default)]
struct Args {
    root: Option<String>,
    /// Empty for that of the kernel.
    cmdline: Vec<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-network-generator"],
    abstract_: "Generate network configuration from the kernel command line.",
    argspec: &["[-- KERNEL_CMDLINE]"],
    man_pages: &["systemd-network-generator.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "root" => args.root = parse_path_argument(opts.arg(), true)?,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.cmdline = opts.args();
    Ok(Some(args))
}

/// The files are not replaced if nothing changes, so that nobody who watches them wakes up.
fn save(dest_dir: &str, name: &str, content: &dyn Display) -> Result {
    let (mut f, temp_path) = generator_open_temporary_unit_file(dest_dir)?;
    let p = format!("{dest_dir}/{name}");
    // Errors while writing are ignored, as by upstream.
    let _ = write!(f, "{content}").and_then(|()| f.flush());
    conservative_rename(&temp_path, &p).map(drop).map_err(|e| {
        let _ = std::fs::remove_file(&temp_path);
        log_error_errno!(e, "Failed to rename '{temp_path}' to '{p}'")
    })
}

/// Goes on after a failure, and returns the first one.
fn context_save(context: &Context, network_dir: &str) -> Result {
    mkdir_p(network_dir, 0o755)
        .map_err(|e| log_error_errno!(e, "Failed to create directory {NETWORK_UNIT_DIRECTORY}"))?;

    let mut r = Ok(());
    for network in context.networks_by_name.values() {
        let name = match network.ifname.as_str() {
            "" => "71-default.network".to_owned(),
            ifname => format!("70-{ifname}.network"),
        };
        r = r.and(save(network_dir, &name, network));
    }
    for netdev in context.netdevs_by_name.values() {
        let name = format!("70-{}.netdev", netdev.ifname);
        r = r.and(save(network_dir, &name, netdev));
    }
    for link in context.links_by_filename.values() {
        let priority = if !link.ifname.is_empty() {
            "70"
        } else if !hw_addr_is_null(&link.mac) {
            "71"
        } else {
            "72"
        };
        let name = format!("{priority}-{}.link", link.filename);
        r = r.and(save(network_dir, &name, link));
    }
    r
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    let root = args.root.as_deref().unwrap_or_default();
    let network_dir = path_join(&[root, NETWORK_UNIT_DIRECTORY]);
    let networkd_conf_dropin_dir = path_join(&[root, NETWORKD_CONF_DROPIN_DIRECTORY]);

    let mut context = Context::default();
    if args.cmdline.is_empty() {
        proc_cmdline_parse(
            |key, value| context.parse_cmdline_item(key, value),
            ProcCmdlineFlags::empty(),
        )
        .map_err(|e| log_warning_errno!(e, "Failed to parse kernel command line"))?;
    }
    for a in &args.cmdline {
        let (key, value) = match a.split_once('=') {
            Some((key, value)) => (key, Some(value)),
            None => (a.as_str(), None),
        };
        context
            .parse_cmdline_item(key, value)
            .map_err(|e| log_warning_errno!(e, "Failed to parse command line \"{a}\""))?;
    }

    context.finalize_bootif();
    context.merge_networks();
    let saved = context_save(&context, &network_dir);

    let pick_up = |credential_prefix, target_dir, filename_suffix| PickUpCredential {
        credential_prefix,
        target_dir,
        filename_suffix,
    };
    let picked_up = pick_up_credentials(&[
        pick_up("network.conf.", &networkd_conf_dropin_dir, ".conf"),
        pick_up("network.link.", &network_dir, ".link"),
        pick_up("network.netdev.", &network_dir, ".netdev"),
        pick_up("network.network.", &network_dir, ".network"),
    ]);
    saved.and(picked_up).map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
