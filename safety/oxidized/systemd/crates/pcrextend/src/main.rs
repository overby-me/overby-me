//! systemd-pcrextend: `src/pcrextend/pcrextend.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcrypto.so.4";
    recommended: "libblkid.so.1";
}

mod varlink;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::efi_loader::efi_measured_os;
use sd_basic::escape::cescape;
use sd_basic::log::{LOG_ERR, LOG_INFO};
use sd_basic::sd_messages::{SD_MESSAGE_TPM_NVPCR_EXTEND, SD_MESSAGE_TPM_PCR_EXTEND};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_error_errno_field, log_info, log_notice,
    log_notice_errno_field, log_struct,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_tpm2::pcrextend_util::{
    pcrextend_file_system_word, pcrextend_login_word, pcrextend_machine_id_word,
    pcrextend_product_id_word,
};
use sd_tpm2::tpm2_util::*;
use sd_userdb::user_record::UserRecord;
use sd_userdb::userdb::{UserDBFlags, userdb_by_name};
use sd_varlink::json::FormatFlags;
use sd_varlink::{InvocationFlags, invocation};

const EXTENSION_STRING_SAFE_LIMIT: usize = 1024;

#[derive(Default)]
struct Args {
    graceful: bool,
    tpm2_device: Option<String>,
    banks: Vec<String>,
    file_system: Option<String>,
    machine_id: bool,
    product_id: bool,
    login: Option<Box<UserRecord>>,
    pcr_mask: u32,
    nvpcr_name: Option<String>,
    event_type: Option<Tpm2UserspaceEventType>,
    varlink: bool,
    words: Vec<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-pcrextend"],
    abstract_: "Extend a TPM2 PCR with boot phase, machine ID, file system ID or user record.",
    argspec: &[
        "WORD",
        "--file-system=PATH",
        "--machine-id",
        "--product-id",
        "--login=UID|USER",
    ],
    man_pages: &["systemd-pcrextend(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("bank", "DIGEST", "Select TPM PCR bank (SHA1, SHA256)"),
    option_long("pcr", "INDEX", "Select TPM PCR index (0…23)"),
    option_long("nvpcr", "NAME", "Select TPM PCR mode nvindex name"),
    option_long("tpm2-device", "PATH", "Use specified TPM2 device"),
    option_long("graceful", "", "Exit gracefully if no TPM2 device is found"),
    option_long(
        "file-system",
        "PATH",
        "Measure UUID/labels of file system into PCR 15",
    ),
    option_long("machine-id", "", "Measure machine ID into PCR 15"),
    option_long(
        "product-id",
        "",
        "Measure SMBIOS product ID into NvPCR 'hardware'",
    ),
    option_long(
        "login",
        "UID|USER",
        "Measure a user's record into NvPCR 'login'",
    ),
    option_long(
        "event-type",
        "TYPE",
        "Event type to include in the event log",
    ),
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
            "bank" => {
                let arg = opts.arg();
                let alg = tpm2_hash_alg_from_string(arg).map_err(|_e| {
                    log_error_synthetic!(Errno::EINVAL, "Unknown bank '{arg}', refusing.")
                })?;
                args.banks
                    .extend(tpm2_hash_alg_to_string(alg).map(str::to_uppercase));
            }
            "pcr" => match opts.arg() {
                "" => args.pcr_mask = 0,
                arg => {
                    let pcr = tpm2_pcr_index_from_string(arg).inspect_err(|e| {
                        log_error_errno_field!(e, "Failed to parse PCR index: {arg}");
                    })?;
                    args.pcr_mask |= 1 << pcr;
                }
            },
            "nvpcr" => {
                let arg = opts.arg();
                if !tpm2_nvpcr_name_is_valid(arg) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "NvPCR name is not valid: {arg}"
                    ));
                }
                args.nvpcr_name = Some(arg.to_owned());
            }
            "tpm2-device" => match opts.arg() {
                "list" => return tpm2_list_devices(true, false).map(|_| None),
                "auto" => args.tpm2_device = None,
                path => args.tpm2_device = Some(path.to_owned()),
            },
            "graceful" => args.graceful = true,
            "file-system" => args.file_system = parse_path_argument(opts.arg(), false)?,
            "machine-id" => args.machine_id = true,
            "product-id" => args.product_id = true,
            "login" => {
                let arg = opts.arg();
                let flags = UserDBFlags::PARSE_NUMERIC | UserDBFlags::SUPPRESS_SHADOW;
                let ur = userdb_by_name(arg, None, flags)
                    .map_err(|e| log_error_errno!(e, "Failed to look up user '{arg}'"))?;
                args.login = Some(Box::new(ur));
            }
            "event-type" => match opts.arg() {
                "help" => {
                    for t in Tpm2UserspaceEventType::ALL {
                        println!("{t}");
                    }
                    return Ok(None);
                }
                arg => {
                    args.event_type =
                        Some(Tpm2UserspaceEventType::from_string(arg).ok_or_else(|| {
                            log_error_errno_field!(
                                Errno::EINVAL,
                                "Failed to parse --event-type= argument: {arg}"
                            )
                        })?);
                }
            },
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    let special = [
        args.file_system.is_some(),
        args.machine_id,
        args.product_id,
        args.login.is_some(),
    ];
    if special.iter().filter(|b| **b).count() > 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--file-system=, --machine-id, --product-id, --login= may not be combined."
        ));
    }
    if args.pcr_mask != 0 && args.nvpcr_name.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--pcr= and --nvpcr= may not be combined."
        ));
    }

    args.varlink = invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?;
    if !args.varlink && args.pcr_mask == 0 && args.nvpcr_name.is_none() {
        if args.file_system.is_some() || args.machine_id {
            args.pcr_mask = 1 << TPM2_PCR_SYSTEM_IDENTITY;
        } else if args.product_id {
            args.nvpcr_name = Some("hardware".to_owned());
        } else if args.login.is_some() {
            args.nvpcr_name = Some("login".to_owned());
        } else {
            args.pcr_mask = 1 << TPM2_PCR_KERNEL_BOOT;
        }
    }
    args.words = opts.args();
    Ok(Some(args))
}

fn escape_and_truncate_data(data: &[u8]) -> String {
    match data.get(..EXTENSION_STRING_SAFE_LIMIT) {
        Some(beginning) if data.len() > EXTENSION_STRING_SAFE_LIMIT => cescape(beginning) + "...",
        _ => cescape(data),
    }
}

/// Without a device this is `EOPNOTSUPP`, since `ENOENT` stands for an NvPCR that is not defined.
fn tpm2_context_new_for_measurement(device: Option<&str>) -> Result<Tpm2Context> {
    tpm2_context_new_or_warn(device).map_err(|e| {
        if e == Errno::ENOENT {
            Errno::EOPNOTSUPP
        } else {
            e
        }
    })
}

/// `banks` are all good ones if there are none.
fn extend_pcr_now(
    device: Option<&str>,
    banks: &[String],
    pcr_mask: u32,
    data: &[u8],
    secret: &[u8],
    event: Option<Tpm2UserspaceEventType>,
) -> Result {
    let c = tpm2_context_new_for_measurement(device)?;
    let found;
    let banks = if banks.is_empty() {
        found = tpm2_get_good_pcr_banks_strv(&c, pcr_mask)
            .map_err(|e| log_error_errno!(e, "Could not verify pcr banks"))?;
        &found
    } else {
        banks
    };
    if banks.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Found a TPM2 without enabled PCR banks. Can't operate."
        ));
    }
    let joined_banks = banks.join(", ");
    let safe = escape_and_truncate_data(data);
    for pcr in pcrs_in_mask(pcr_mask) {
        log_debug!("Measuring '{safe}' into PCR index {pcr}, banks {joined_banks}.");
        tpm2_pcr_extend_bytes(&c, banks, pcr, data, secret, event, Some(&safe))
            .map_err(|e| log_error_errno!(e, "Could not extend PCR"))?;
        log_struct!(
            LOG_INFO,
            [
                "MESSAGE_ID" => SD_MESSAGE_TPM_PCR_EXTEND,
                "MEASURING" => safe,
                "PCR" => pcr,
                "BANKS" => joined_banks,
            ],
            "Extended PCR index {pcr} with '{safe}' (banks {joined_banks})."
        );
    }
    Ok(())
}

/// `ENOBUFS` if the TPM has no space left, and `ENETDOWN` if the NvPCR was not initialized in this boot: both are quiet.
fn extend_nvpcr_now(
    device: Option<&str>,
    name: &str,
    data: &[u8],
    secret: &[u8],
    event: Option<Tpm2UserspaceEventType>,
) -> Result {
    let c = tpm2_context_new_for_measurement(device)?;
    let safe = escape_and_truncate_data(data);
    log_debug!("Measuring '{safe}' into NvPCR index '{name}'.");
    tpm2_nvpcr_extend_bytes(&c, None, name, data, secret, event, Some(&safe)).map_err(
        |e| match e {
            Errno::ENOBUFS | Errno::ENETDOWN => e,
            _ => log_error_errno!(e, "Could not extend NvPCR"),
        },
    )?;
    log_struct!(
        LOG_INFO,
        ["MESSAGE_ID" => SD_MESSAGE_TPM_NVPCR_EXTEND, "MEASURING" => safe, "NVPCR" => name],
        "Extended NvPCR index '{name}' with '{safe}'."
    );
    Ok(())
}

/// What to measure, and as what.
fn word_and_event(args: &Args) -> Result<(String, Tpm2UserspaceEventType)> {
    let no_words = || {
        if args.words.is_empty() {
            Ok(())
        } else {
            Err(log_error_synthetic!(Errno::EINVAL, "Expected no argument."))
        }
    };
    if let Some(path) = &args.file_system {
        no_words()?;
        Ok((
            pcrextend_file_system_word(path)?.0,
            Tpm2UserspaceEventType::Filesystem,
        ))
    } else if args.machine_id {
        no_words()?;
        Ok((
            pcrextend_machine_id_word()?,
            Tpm2UserspaceEventType::MachineId,
        ))
    } else if args.product_id {
        no_words()?;
        Ok((
            pcrextend_product_id_word()?,
            Tpm2UserspaceEventType::ProductId,
        ))
    } else if let Some(ur) = &args.login {
        no_words()?;
        Ok((pcrextend_login_word(ur)?, Tpm2UserspaceEventType::Login))
    } else {
        let [word] = args.words.as_slice() else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Expected a single argument."
            ));
        };
        // Words are written one after the other with colons in between, where an empty one would not be seen.
        if word.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "String to measure cannot be empty, refusing."
            ));
        }
        Ok((word.clone(), Tpm2UserspaceEventType::Phase))
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    if args.varlink {
        return varlink::vl_server().map(|_| 0);
    }

    let (word, event) = word_and_event(&args)?;
    let event = Some(args.event_type.unwrap_or(event));

    if args.graceful && !tpm2_is_mostly_supported() {
        log_notice!("No complete TPM2 support detected, exiting gracefully.");
        return Ok(0);
    }
    if !efi_measured_os(LOG_ERR)? {
        log_info!(
            "OS measurements not explicitly requested and kernel stub did not measure kernel image into PCR {TPM2_PCR_KERNEL_BOOT}, skipping userspace measurement, too."
        );
        return Ok(0);
    }

    let device = args.tpm2_device.as_deref();
    let r = match &args.nvpcr_name {
        Some(name) => extend_nvpcr_now(device, name, word.as_bytes(), &[], event),
        None => extend_pcr_now(
            device,
            &args.banks,
            args.pcr_mask,
            word.as_bytes(),
            &[],
            event,
        ),
    };
    let name = args.nvpcr_name.as_deref().unwrap_or_default();
    match r {
        // Whatever is only missing must not stop the boot. What is broken does.
        Err(Errno::EOPNOTSUPP) if args.graceful => {
            log_notice_errno_field!(
                Errno::EOPNOTSUPP,
                "TPM2 cannot be used for measurement (no usable PCR bank, missing device, or missing crypto support), skipping gracefully."
            );
        }
        Err(Errno::ENETDOWN) if args.graceful => {
            log_notice_errno_field!(
                Errno::ENETDOWN,
                "NvPCR '{name}' is not initialized, skipping gracefully."
            );
        }
        Err(Errno::ENOBUFS) if args.graceful => {
            log_notice_errno_field!(
                Errno::ENOBUFS,
                "TPM NV index space is exhausted, NvPCR '{name}' could not be initialized, skipping gracefully."
            );
        }
        r => r?,
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
