//! systemd-hibernate-resume: `src/hibernate-resume/hibernate-resume.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use hibernate_resume::hibernate_resume_config::{
    HibernateInfo, acquire_hibernate_info, compare_hibernate_location_and_warn,
    get_efi_hibernate_location,
};
use nix::sys::stat::{Mode, stat, umask};
use sd_basic::devnum_util::format_devnum;
use sd_basic::hibernate_util::{clear_efi_hibernate_location_and_warn, write_resume_config};
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{LOG_ERR, LOG_INFO, LOG_WARNING};
use sd_basic::parse_util::safe_atou64;
use sd_basic::stat_util::stat_verify_block;
use sd_basic::{Errno, Result, log_error_errno, log_full, log_full_errno_field, log_notice};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, VERSION, option_long};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::json::FormatFlags;

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-hibernate-resume"],
        abstract_: "Initiate resume from hibernation.",
        argspec: &["[DEVICE [OFFSET]]", "--clear"],
        man_pages: &["systemd-hibernate-resume(8)"],
        ..CommandDescription::EMPTY
    })],
    options: &[
        HELP,
        VERSION,
        option_long(
            "clear",
            "",
            "Clear hibernation storage information from EFI and exit",
        ),
        INTROSPECT_CLI,
    ],
};

/// Whether to clear, and the arguments. None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(bool, Vec<String>)>> {
    let mut clear = false;
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "clear" => clear = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            _ => return CLI.command_print_help(None).map(|_| None),
        }
    }
    if opts.n_args() > 0 && clear {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Extraneous arguments specified with --clear, refusing."
        ));
    }
    Ok(Some((clear, opts.args())))
}

fn setup_hibernate_info_and_warn() -> Result<Option<HibernateInfo>> {
    match acquire_hibernate_info() {
        Err(e @ Errno::ENODEV) => {
            log_full_errno_field!(LOG_INFO, e, "No resume device found, exiting.");
            Ok(None)
        }
        info => {
            let info = info?;
            compare_hibernate_location_and_warn(&info);
            Ok(Some(info))
        }
    }
}

/// Only if it is about this system, since a live CD would not resume from it and must not erase it either.
fn action_clear() -> Result {
    if get_efi_hibernate_location()?.is_some() && clear_efi_hibernate_location_and_warn()? {
        log_notice!("Successfully cleared HibernateLocation EFI variable.");
    }
    Ok(())
}

fn info_from_arguments(args: &[String]) -> Result<HibernateInfo> {
    let offset = match args.get(1) {
        Some(offset) => safe_atou64(offset)
            .map_err(|e| log_error_errno!(e, "Failed to parse resume offset {offset}"))?,
        None => 0,
    };
    Ok(HibernateInfo {
        device: args[0].clone(),
        offset,
        ..Default::default()
    })
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let Some((clear, args)) = parse_argv(argv)? else {
        return Ok(0);
    };
    if args.len() > 2 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program expects zero, one, or two arguments."
        ));
    }

    umask(Mode::from_bits_truncate(0o022));

    if clear {
        return action_clear().map(|()| 0);
    }

    if !in_initrd() {
        return Err(log_error_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Not running in initrd, refusing to initiate resume from hibernation."
        ));
    }

    let info = if args.is_empty() {
        let Some(info) = setup_hibernate_info_and_warn()? else {
            return Ok(0);
        };
        if info.efi.is_some() {
            // Whether this works or not, it is not to be tried again at the next boot.
            let _ = clear_efi_hibernate_location_and_warn();
        }
        info
    } else {
        info_from_arguments(&args)?
    };
    let device = &info.device;

    let st = stat(device.as_str())
        .map_err(|e| log_error_errno!(e, "Failed to stat resume device '{device}'"))?;
    stat_verify_block(&st).map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e,
            "Resume device '{device}' is not a block device."
        )
    })?;

    // Does not return if there was something to resume.
    let r = write_resume_config(st.st_rdev, info.offset, device);
    let level = if r.is_err() || info.efi.is_some() {
        LOG_WARNING
    } else {
        LOG_INFO
    };
    let message = format!(
        "Unable to resume from device '{device}' ({}) offset {}, continuing boot process.",
        format_devnum(st.st_rdev),
        info.offset
    );
    match r {
        Ok(()) => log_full!(level, "{message}"),
        Err(e) => {
            log_full_errno_field!(level, e, "{message}");
        }
    }
    r.map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
