//! systemd-tpm2-clear: `src/tpm2-setup/tpm2-clear.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::env_util::secure_getenv_bool;
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::log::LOG_NOTICE;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool};
use sd_basic::sd_messages::SD_MESSAGE_TPM2_CLEAR_REQUESTED;
use sd_basic::{Errno, Result, log_error_errno, log_info, log_notice, log_struct};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_tpm2::tpm2_util::tpm2_is_fully_supported;
use sd_varlink::json::FormatFlags;

const PPI_REQUEST: &str = "/sys/class/tpm/tpm0/ppi/request";

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-tpm2-clear"],
    abstract_: "Request clearing of the TPM2 from PC firmware.",
    man_pages: &["systemd-tpm2-clear.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("graceful", "", "Exit gracefully if no TPM2 device is found"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// Whether to be graceful, `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<bool>> {
    let mut graceful = false;
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "graceful" => graceful = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program expects no arguments."
        ));
    }
    Ok(Some(graceful))
}

fn clear_is_allowed() -> Result<bool> {
    match secure_getenv_bool("SYSTEMD_TPM2_ALLOW_CLEAR") {
        Err(Errno::ENXIO) => {}
        r => {
            return r.map_err(|e| log_error_errno!(e, "Failed to parse $SYSTEMD_TPM2_ALLOW_CLEAR"));
        }
    }
    proc_cmdline_get_bool(
        "systemd.tpm2_allow_clear",
        ProcCmdlineFlags::TRUE_WHEN_MISSING,
    )
    .map(|b| b.unwrap_or(true))
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to parse systemd.tpm2_allow_clear kernel command line argument"
        )
    })
}

fn request_tpm2_clear() -> Result {
    if !clear_is_allowed()? {
        log_info!("Clearing TPM2 disabled, exiting early.");
        return Ok(());
    }
    // Operation 5 of the TCG's physical presence interface is "clear"
    write_string_file(PPI_REQUEST, "5", WriteStringFileFlags::empty()).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to request TPM2 clearing via PPI, unable to write to {PPI_REQUEST}"
        )
    })?;
    log_struct!(
        LOG_NOTICE,
        ["MESSAGE_ID" => SD_MESSAGE_TPM2_CLEAR_REQUESTED],
        "Requested TPM2 clearing via PPI. Firmware will verify with user and clear TPM on reboot."
    );
    Ok(())
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(graceful) = parse_argv(argv)? else {
        return Ok(0);
    };
    // A TPM that we cannot set up again after the reboot must not lose anything by accident.
    if graceful && !tpm2_is_fully_supported() {
        log_notice!("No complete TPM2 support detected, exiting gracefully.");
        return Ok(0);
    }
    request_tpm2_clear()?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
