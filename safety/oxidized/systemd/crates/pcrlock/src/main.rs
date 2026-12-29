//! systemd-pcrlock: `src/pcrlock/pcrlock.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcrypto.so.4";
    recommended: "libblkid.so.1", "libselinux.so.1";
}

mod event_log;
mod lock;
mod pcrlock_firmware;
mod policy;
mod predict;
mod show;
mod varlink;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::label_util::mac_init;
use sd_basic::log::LOG_ERR;
use sd_basic::parse_util::safe_atou_full;
use sd_basic::path_util::filename_is_valid;
use sd_basic::string_util::empty_or_dash;
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, string_table};
use sd_boot_shared::boot_entry::{BootEntryToken, parse_boot_entry_token_type};
use sd_shared::crypto_util::dlopen_libcrypto;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{HELP, INTROSPECT_CLI, JSON, NO_PAGER, Opt, VERSION, option, option_long};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_boolean_argument, parse_json_argument, parse_path_argument};
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, VerbFunc, command, verb,
    verb_default_noarg, verb_group, verb_noarg,
};
use sd_tpm2::tpm2_util::tpm2_parse_pcr_argument_to_mask;
use sd_tpm2::tss::{TPM2_HANDLE, TPM2_NV_INDEX_FIRST, TPM2_NV_INDEX_LAST};
use sd_varlink::json::FormatFlags;
use sd_varlink::{InvocationFlags, invocation};

string_table! {
    /// What to do about the PIN that allows writing to the NV index if the PCRs do not match anymore.
    pub enum RecoveryPinMode {
        /// Make one up and do not show it, also "no".
        Hide = "hide",
        /// Make one up and show it.
        Show = "show",
        /// Ask for one, also "yes".
        Query = "query",
    }
}

pub struct Args {
    pager_flags: PagerFlags,
    json_format_flags: FormatFlags,
    components: Vec<String>,
    /// 0 for the default
    pcr_mask: u32,
    pcrlock_path: Option<String>,
    /// Without a path: write to the default one instead of standard output.
    pcrlock_auto: bool,
    raw_description: bool,
    location_start: Option<String>,
    location_end: Option<String>,
    /// 0 for a random one
    nv_index: TPM2_HANDLE,
    recovery_pin: RecoveryPinMode,
    policy_path: Option<String>,
    force: bool,
    entry_token: BootEntryToken,
    strict: bool,
    varlink: bool,
    quiet: bool,
    abbreviate_hash: usize,
    verb: Vec<String>,
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();

const fn verb_optional_arg(
    f: VerbFunc<Args>,
    name: &'static str,
    argspec: &'static [&'static str],
    help: &'static str,
) -> Item<Args> {
    verb(f, name, argspec, VERB_ANY, 2, NO_FLAGS, help)
}

const ITEMS: &[Item<Args>] = &[
    command(CommandDescription {
        names: &["systemd-pcrlock"],
        abstract_: "Manage a TPM2 PCR lock.",
        man_pages: &["systemd-pcrlock(8)"],
        ..CommandDescription::EMPTY
    }),
    verb_default_noarg(show::verb_show_log, "log", "Show measurement log"),
    verb_noarg(
        show::verb_show_cel,
        "cel",
        "Show measurement log in TCG CEL-JSON format",
    ),
    verb_noarg(
        show::verb_list_components,
        "list-components",
        "List defined .pcrlock components",
    ),
    verb_noarg(predict::verb_predict, "predict", "Predict PCR values"),
    verb_noarg(
        policy::verb_make_policy,
        "make-policy",
        "Predict PCR values and generate TPM2 policy from it",
    ),
    verb_noarg(
        policy::verb_remove_policy,
        "remove-policy",
        "Remove TPM2 policy",
    ),
    verb_noarg(
        policy::verb_is_supported,
        "is-supported",
        "Tests if TPM2 supports necessary features",
    ),
    verb_group("Protections"),
    verb_optional_arg(
        lock::verb_lock_firmware,
        "lock-firmware-code",
        &[],
        "Generate a .pcrlock file from current firmware code",
    )
    .data(lock::FIRMWARE_CODE),
    verb_noarg(
        lock::verb_unlock_firmware,
        "unlock-firmware-code",
        "Remove .pcrlock file for firmware code",
    )
    .data(lock::FIRMWARE_CODE),
    verb_optional_arg(
        lock::verb_lock_firmware,
        "lock-firmware-config",
        &[],
        "Generate a .pcrlock file from current firmware configuration",
    ),
    verb_noarg(
        lock::verb_unlock_firmware,
        "unlock-firmware-config",
        "Remove .pcrlock file for firmware configuration",
    ),
    verb_noarg(
        lock::verb_lock_secureboot_policy,
        "lock-secureboot-policy",
        "Generate a .pcrlock file from current SecureBoot policy",
    ),
    verb_noarg(
        lock::verb_unlock_secureboot_policy,
        "unlock-secureboot-policy",
        "Remove .pcrlock file for SecureBoot policy",
    ),
    verb_noarg(
        lock::verb_lock_secureboot_authority,
        "lock-secureboot-authority",
        "Generate a .pcrlock file from current SecureBoot authority",
    ),
    verb_noarg(
        lock::verb_unlock_secureboot_authority,
        "unlock-secureboot-authority",
        "Remove .pcrlock file for SecureBoot authority",
    ),
    verb_optional_arg(
        lock::verb_lock_gpt,
        "lock-gpt",
        &["[DISK]"],
        "Generate a .pcrlock file from GPT header",
    ),
    verb_noarg(
        lock::verb_unlock_gpt,
        "unlock-gpt",
        "Remove .pcrlock file for GPT header",
    ),
    verb_optional_arg(
        lock::verb_lock_pe,
        "lock-pe",
        &["[BINARY]"],
        "Generate a .pcrlock file from PE binary",
    ),
    verb_noarg(
        lock::verb_unlock_simple,
        "unlock-pe",
        "Remove .pcrlock file for PE binary",
    ),
    verb_optional_arg(
        lock::verb_lock_uki,
        "lock-uki",
        &["[UKI]"],
        "Generate a .pcrlock file from UKI PE binary",
    ),
    verb_noarg(
        lock::verb_unlock_simple,
        "unlock-uki",
        "Remove .pcrlock file for UKI PE binary",
    ),
    verb_noarg(
        lock::verb_lock_machine_id,
        "lock-machine-id",
        "Generate a .pcrlock file from current machine ID",
    ),
    verb_noarg(
        lock::verb_unlock_machine_id,
        "unlock-machine-id",
        "Remove .pcrlock file for machine ID",
    ),
    verb_optional_arg(
        lock::verb_lock_file_system,
        "lock-file-system",
        &["[PATH]"],
        "Generate a .pcrlock file from current root fs + /var/",
    ),
    verb_optional_arg(
        lock::verb_unlock_file_system,
        "unlock-file-system",
        &["[PATH]"],
        "Remove .pcrlock file for root fs + /var/",
    ),
    verb_optional_arg(
        lock::verb_lock_kernel_cmdline,
        "lock-kernel-cmdline",
        &["[FILE]"],
        "Generate a .pcrlock file from kernel command line",
    ),
    verb_noarg(
        lock::verb_unlock_kernel_cmdline,
        "unlock-kernel-cmdline",
        "Remove .pcrlock file for kernel command line",
    ),
    verb_optional_arg(
        lock::verb_lock_kernel_initrd,
        "lock-kernel-initrd",
        &["FILE"],
        "Generate a .pcrlock file from an initrd file",
    ),
    verb_noarg(
        lock::verb_unlock_kernel_initrd,
        "unlock-kernel-initrd",
        "Remove .pcrlock file for an initrd file",
    ),
    verb_optional_arg(
        lock::verb_lock_raw,
        "lock-raw",
        &["[FILE]"],
        "Generate a .pcrlock file from raw data",
    ),
    verb_noarg(
        lock::verb_unlock_simple,
        "unlock-raw",
        "Remove .pcrlock file for raw data",
    ),
    verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    JSON,
    option_long("full", "", "Print full hash in measurement log"),
    option_long(
        "raw-description",
        "",
        "Show raw firmware record data as description in table",
    ),
    option_long("pcr", "NR", "Generate .pcrlock for specified PCR"),
    option_long(
        "nv-index",
        "NUMBER",
        "Use the specified NV index, instead of a random one",
    ),
    option_long(
        "components",
        "PATH",
        "Directory to read .pcrlock files from",
    ),
    option_long(
        "location",
        "START[:END]",
        "Do not process components beyond this component name",
    ),
    option_long(
        "recovery-pin",
        "MODE",
        "Controls whether to show, hide, or ask for a recovery PIN",
    ),
    option_long(
        "pcrlock",
        "PATH",
        ".pcrlock file to write expected PCR measurement to",
    ),
    option_long("policy", "PATH", "JSON file to write policy output to"),
    option_long(
        "force",
        "",
        "Write policy even if it matches existing policy",
    ),
    option_long(
        "entry-token",
        "TOKEN",
        "Boot entry token to use for this installation (machine-id, os-id, os-image-id, auto, literal:\u{2026})",
    ),
    option_long(
        "strict",
        "BOOL",
        "Require all PCRs configured via --pcr= included in policy",
    ),
    option("q", "quiet", "", "Suppress unnecessary output"),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

fn parse_nv_index(arg: &str) -> Result<TPM2_HANDLE> {
    if arg.is_empty() {
        return Ok(0);
    }
    let u = safe_atou_full(arg, 16).inspect_err(|e| {
        log_error_errno_field!(e, "Failed to parse --nv-index= argument: {arg}");
    })?;
    if !(TPM2_NV_INDEX_FIRST..=TPM2_NV_INDEX_LAST).contains(&u) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Argument for --nv-index= outside of valid range 0x{TPM2_NV_INDEX_FIRST:x}\u{2026}0x{TPM2_NV_INDEX_LAST:x}: 0x{u:x}"
        ));
    }
    Ok(u)
}

/// The first and the last component after which the policy may be used.
fn parse_location(arg: &str) -> Result<(Option<String>, Option<String>)> {
    if arg.is_empty() {
        return Ok((None, None));
    }
    let (start, end) = arg.split_once(':').unwrap_or((arg, arg));
    if let Some(bad) = [start, end].into_iter().find(|s| !filename_is_valid(s)) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Location string invalid, refusing: {bad}"
        ));
    }
    Ok((Some(start.into()), Some(end.into())))
}

fn parse_path_or_dash(arg: &str) -> Result<Option<String>> {
    if empty_or_dash(arg) {
        Ok(None)
    } else {
        parse_path_argument(arg, false)
    }
}

fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        pager_flags: PagerFlags::empty(),
        json_format_flags: FormatFlags::OFF | FormatFlags::NEWLINE,
        components: Vec::new(),
        pcr_mask: 0,
        pcrlock_path: None,
        pcrlock_auto: true,
        raw_description: false,
        // All of userspace: from after 750-enter-initrd.pcrlock to before 950-shutdown.pcrlock.
        location_start: Some("760-".into()),
        location_end: Some("940-".into()),
        nv_index: 0,
        recovery_pin: RecoveryPinMode::Hide,
        policy_path: None,
        force: false,
        entry_token: BootEntryToken::default(),
        strict: false,
        varlink: false,
        quiet: false,
        // As git does
        abbreviate_hash: 7,
        verb: Vec::new(),
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "full" => args.abbreviate_hash = usize::MAX,
            "raw-description" => args.raw_description = true,
            "pcr" => {
                let mut mask = Some(args.pcr_mask);
                tpm2_parse_pcr_argument_to_mask(opts.arg(), &mut mask).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse PCR specification: {}", opts.arg());
                })?;
                args.pcr_mask = mask.unwrap_or(0);
            }
            "nv-index" => args.nv_index = parse_nv_index(opts.arg())?,
            "components" => args
                .components
                .extend(parse_path_argument(opts.arg(), false)?),
            "location" => (args.location_start, args.location_end) = parse_location(opts.arg())?,
            "recovery-pin" => {
                args.recovery_pin =
                    RecoveryPinMode::from_string_with_boolean(opts.arg(), RecoveryPinMode::Query)
                        .ok_or_else(|| {
                        log_error_errno_field!(
                            Errno::EINVAL,
                            "Failed to parse --recovery-pin= mode: {}",
                            opts.arg()
                        )
                    })?;
            }
            "pcrlock" => {
                args.pcrlock_path = parse_path_or_dash(opts.arg())?;
                args.pcrlock_auto = false;
            }
            "policy" => args.policy_path = parse_path_or_dash(opts.arg())?,
            "force" => args.force = true,
            "entry-token" => args.entry_token = parse_boot_entry_token_type(opts.arg())?,
            "strict" => args.strict = parse_boolean_argument("--strict", Some(opts.arg()))?,
            "quiet" => args.quiet = true,
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!("option without a handler: {c}"),
        }
    }

    args.varlink = invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?;
    if args.varlink {
        args.pager_flags |= PagerFlags::DISABLE;
    }
    args.verb = opts.args();
    Ok(Some(args))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    mac_init()?;
    let Some(mut args) = parse_argv(argv)? else {
        return Ok(0);
    };
    dlopen_libcrypto(LOG_ERR)?;
    if args.varlink {
        return varlink::vl_server(&mut args).map(|()| 0);
    }
    let verb = std::mem::take(&mut args.verb);
    CLI.dispatch_verb(&verb, &mut args)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
