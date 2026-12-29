//! systemd-factory-reset: `src/factory-reset/factory-reset-tool.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::efivars::{
    efi_set_variable, efi_set_variable_string, efi_systemd_variable, is_efi_boot,
};
use sd_basic::errno::errno_is_device_absent;
use sd_basic::fs_util::touch;
use sd_basic::id128::sd_id128_get_boot;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::os_util::parse_os_release;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_full_errno, log_info};
use sd_device::{DeviceAction, DeviceEnumerator, log_device_full_errno, udev_available};
use sd_dissect::factory_reset::{FactoryResetMode, factory_reset_mode};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::verbs::{Cli, CommandDescription, Item, command, verb_default_noarg, verb_noarg};
use sd_varlink::interfaces::varlink_io_systemd_factory_reset::VL_INTERFACE_IO_SYSTEMD_FACTORY_RESET;
use sd_varlink::json::{self, FormatFlags, Map, Value};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{InvocationFlags, Link, MethodFlags, Server, ServerFlags};

#[derive(Default)]
struct Args {
    retrigger: bool,
    quiet: bool,
    varlink: bool,
}

const ITEMS: &[Item<Args>] = &[
    command(CommandDescription {
        names: &["systemd-factory-reset"],
        abstract_: "Query, request, or cancel a factory reset operation.",
        man_pages: &["systemd-factory-reset(8)"],
        ..CommandDescription::EMPTY
    }),
    verb_default_noarg(verb_status, "status", "Report current factory reset status"),
    verb_noarg(
        verb_request,
        "request",
        "Request a factory reset on next boot",
    ),
    verb_noarg(
        verb_cancel,
        "cancel",
        "Cancel a prior factory reset request for next boot",
    ),
    verb_noarg(
        verb_complete,
        "complete",
        "Mark a factory reset as complete",
    ),
];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("retrigger", "", "Retrigger block devices"),
    option("q", "quiet", "", "Suppress output"),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// The verb and its arguments. None if there is nothing left to do.
#[expect(
    clippy::unreachable,
    reason = "the parser only returns what OPTIONS has"
)]
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "retrigger" => args.retrigger = true,
            "quiet" => args.quiet = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            _ => unreachable!(),
        }
    }
    args.varlink = sd_varlink::invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?;
    Ok(Some(opts.args()))
}

/// The exit status tells the most important states apart as well.
fn verb_status(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let f = factory_reset_mode()
        .map_err(|e| log_error_errno!(e, "Failed to determine factory reset mode"))?;
    if !args.quiet {
        println!("{f}");
    }
    Ok(match f {
        FactoryResetMode::On => 10,
        FactoryResetMode::Pending => 11,
        _ => 0,
    })
}

fn current_mode() -> Result<FactoryResetMode> {
    factory_reset_mode()
        .map_err(|e| log_error_errno!(e, "Failed to determine current factory reset mode"))
}

fn verb_request(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    match current_mode()? {
        FactoryResetMode::On => {
            return Err(log_error_synthetic!(
                Errno::EBUSY,
                "System is currently in factory reset mode, refusing to request another one."
            ));
        }
        FactoryResetMode::Pending => {
            if !args.quiet {
                log_info!("Factory reset already requested, skipping.");
            }
            return Ok(0);
        }
        _ => {}
    }
    if !is_efi_boot() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Not an EFI boot, requesting factory reset via EFI variable not supported."
        ));
    }

    let [id, image_id, version_id, image_version] =
        parse_os_release(None, ["ID", "IMAGE_ID", "VERSION_ID", "IMAGE_VERSION"])
            .map_err(|e| log_error_errno!(e, "Failed to parse os-release"))?;
    let Some(id) = id else {
        return Err(log_error_synthetic!(
            Errno::EBADR,
            "os-release data lacks ID= field, refusing."
        ));
    };
    let boot_id = sd_id128_get_boot().map_err(|e| log_error_errno!(e, "Failed to get boot ID"))?;

    // Nobody reads the versions, since those that request and those that execute a reset may differ. They are
    // there for debugging.
    let mut v = Map::new();
    v.insert("osReleaseId".into(), id.into());
    for (key, value) in [
        ("osReleaseVersionId", version_id),
        ("osReleaseImageId", image_id),
        ("osReleaseImageVersion", image_version),
    ] {
        if let Some(value) = value.filter(|s| !s.is_empty()) {
            v.insert(key.into(), value.into());
        }
    }
    v.insert("bootId".into(), boot_id.to_string().into());
    let formatted = json::format(&Value::from(v), FormatFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to format JSON object"))?;

    efi_set_variable_string(&efi_systemd_variable("FactoryResetRequest"), &formatted)
        .map_err(|e| log_error_errno!(e, "Failed to set EFI variable FactoryResetRequest"))?;
    log_debug!("Set EFI variable FactoryResetRequest to '{formatted}'.");
    if !args.quiet {
        log_info!("Factory reset requested.");
    }
    Ok(0)
}

fn verb_cancel(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    match current_mode()? {
        FactoryResetMode::On => {
            return Err(log_error_synthetic!(
                Errno::EBUSY,
                "System already executing factory reset, cannot cancel."
            ));
        }
        FactoryResetMode::Pending => {}
        _ => {
            if !args.quiet {
                log_info!("No factory reset has been requested, cannot cancel, skipping.");
            }
            return Ok(0);
        }
    }
    if !is_efi_boot() {
        return Err(log_error_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Not an EFI boot, cannot remove FactoryResetMode EFI variable, not cancelling."
        ));
    }
    efi_set_variable(&efi_systemd_variable("FactoryResetRequest"), &[])
        .map_err(|e| log_error_errno!(e, "Failed to remove FactoryResetRequest EFI variable"))?;
    if !args.quiet {
        log_info!("Factory reset cancelled.");
    }
    Ok(0)
}

/// Partitions went away or were created again, and some of them only count once factory reset mode is left:
/// /dev/disk/gpt-auto-root is created after that.
fn retrigger_block_devices(args: &Args) -> Result {
    if !udev_available() {
        if !args.quiet {
            log_info!("Skipping triggering of block devices, as udev is not available.");
        }
        return Ok(());
    }
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_subsystem("block", true);
    if !args.quiet {
        log_info!("Retriggering block devices.");
    }
    for d in e.devices() {
        if let Err(e) = d.trigger(DeviceAction::Change) {
            let level = if errno_is_device_absent(e) {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_device_full_errno!(&d, level, e, "Failed to trigger block device, ignoring");
        }
    }
    Ok(())
}

fn verb_complete(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    const COMPLETE: &str = "/run/systemd/factory-reset-complete";
    let f = factory_reset_mode()
        .map_err(|e| log_error_errno!(e, "Failed to determine factory reset mode"))?;
    log_debug!("Current factory reset mode is: {f}");
    if f != FactoryResetMode::On {
        if !args.quiet {
            log_info!(
                "Attempted to leave factory reset mode, even though we are not in factory reset mode. Ignoring."
            );
        }
        return Ok(0);
    }

    if is_efi_boot()
        && let Err(e) = efi_set_variable(&efi_systemd_variable("FactoryResetRequest"), &[])
    {
        let level = if e == Errno::ENOENT {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno!(
            level,
            e,
            "Failed to remove FactoryResetRequest EFI variable"
        );
    }
    touch(COMPLETE).map_err(|e| log_error_errno!(e, "Failed to create {COMPLETE} file"))?;
    if !args.quiet {
        log_info!("Successfully left factory reset mode.");
    }
    if args.retrigger {
        let _ = retrigger_block_devices(args);
    }
    Ok(0)
}

fn vl_method_get_factory_reset_mode(
    _: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch(parameters, &[], &mut ())?;
    let f = factory_reset_mode()?;
    link.reply(sd_basic::json::json!({ "mode": f.to_string() }))
}

fn vl_method_can_request_factory_reset(
    _: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch(parameters, &[], &mut ())?;
    link.reply(sd_basic::json::json!({ "supported": is_efi_boot() }))
}

fn varlink_service(args: &mut Args) -> Result<i32> {
    let server: Server<Args> = varlink_server_new(ServerFlags::empty());
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_FACTORY_RESET)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[
            (
                "io.systemd.FactoryReset.GetFactoryResetMode",
                vl_method_get_factory_reset_mode,
            ),
            (
                "io.systemd.FactoryReset.CanRequestFactoryReset",
                vl_method_can_request_factory_reset,
            ),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    server
        .loop_auto(args)
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))?;
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let mut args = Args::default();
    let Some(verb_args) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };
    if args.varlink {
        return varlink_service(&mut args);
    }
    CLI.dispatch_verb(&verb_args, &mut args)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
