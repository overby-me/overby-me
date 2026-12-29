//! systemd-cryptenroll: `src/cryptenroll/cryptenroll.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcryptsetup.so.12";
    suggested: "libcrypto.so.4", "libfido2.so.1", "libp11-kit.so.0", "libpwquality.so.1";
}

mod context;
mod cryptenroll_fido2;
mod cryptenroll_interactive;
mod cryptenroll_list;
mod cryptenroll_password;
mod cryptenroll_pkcs11;
mod cryptenroll_recovery;
mod cryptenroll_tpm2;
mod cryptenroll_varlink;
mod cryptenroll_wipe;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::blockdev_util::{block_get_originating, get_block_device};
use sd_basic::cpu_set_util::cpus_online;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::initrd_util::in_initrd;
use sd_basic::limits_util::physical_memory_scale;
use sd_basic::log::LOG_ERR;
use sd_basic::memory_util::Erased;
use sd_basic::parse_util::{parse_boolean, parse_size, safe_atou, safe_atou_full};
use sd_basic::process_util::safe_mlockall;
use sd_basic::prompt_util::chrome_hide;
use sd_basic::terminal_util::any_key_to_proceed;
use sd_basic::time::{USEC_PER_MSEC, Usec, now, parse_sec};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_error_errno_field,
    log_info, log_notice, log_warning, log_warning_errno,
};
use sd_device::Device;
use sd_dissect::blockdev_list::{BlockDevListFlags, blockdev_list_print};
use sd_shared::crypto_util::{
    ARGON2ID_PARAMETERS_DEFAULT, Argon2IdParameters, dlopen_libcrypto_has_argon2id,
    kdf_argon2id_derive,
};
use sd_shared::cryptsetup_util::{
    CRYPT_LUKS2, CryptDevice, cryptsetup_get_token_as_json, dlopen_cryptsetup,
    errno_is_cryptsetup_token_skip,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, NO_PAGER, Opt, VERSION, option_group, option_long};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_boolean_argument, parse_path_argument};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_tpm2::tpm2_util::{
    TPM2_PCR_KERNEL_BOOT, tpm2_is_mostly_supported, tpm2_list_devices,
    tpm2_parse_pcr_argument_append, tpm2_parse_pcr_argument_to_mask, tpm2_pcrlock_search_file,
};
use sd_userdb::user_record::pkcs11_uri_valid;
use sd_varlink::json::FormatFlags;
use sd_varlink::{InvocationFlags, invocation};

use crate::context::{EnrollContext, EnrollType, Tpm2WithPin, UnlockType, WipeScope};
use crate::cryptenroll_fido2::{
    enroll_fido2, fido2_find_device_auto, fido2_list_devices, load_volume_key_fido2,
    parse_fido2_algorithm,
};
use crate::cryptenroll_interactive::cryptenroll_run_interactive;
use crate::cryptenroll_list::list_enrolled;
use crate::cryptenroll_password::{
    enroll_password, load_volume_key_empty, load_volume_key_keyfile, load_volume_key_password,
};
use crate::cryptenroll_pkcs11::{enroll_pkcs11, pkcs11_find_token_auto, pkcs11_list_tokens};
use crate::cryptenroll_recovery::enroll_recovery;
use crate::cryptenroll_tpm2::{enroll_tpm2, load_volume_key_tpm2};
use crate::cryptenroll_varlink::cryptenroll_varlink_server;
use crate::cryptenroll_wipe::wipe_slots;

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-cryptenroll"],
    abstract_: "Enroll a security token or authentication credential to a LUKS volume.",
    argspec: &["[BLOCK-DEVICE]"],
    man_pages: &["systemd-cryptenroll(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    option_long(
        "list-devices",
        "",
        "List candidate block devices to operate on",
    ),
    option_long("wipe-slot", "SLOT1,SLOT2,…", "Wipe specified slots"),
    option_long(
        "firstboot",
        "",
        "Interactively enroll a credential (first-boot wizard)",
    ),
    option_long(
        "prompt-suppress",
        "TYPE1,TYPE2,…",
        "Skip the --firstboot wizard if a slot of any listed type exists",
    ),
    option_long(
        "chrome",
        "BOOL",
        "In first-boot mode: if false don't show colour bar at top and bottom of terminal",
    ),
    option_long(
        "mute-console",
        "BOOL",
        "In first-boot mode, tell kernel/PID 1 to not write to the console while running",
    ),
    option_group("Unlocking"),
    option_long(
        "unlock-empty",
        "",
        "Use an empty password to unlock the volume",
    ),
    option_long("unlock-key-file", "PATH", "Use a file to unlock the volume"),
    option_long(
        "unlock-fido2-device",
        "PATH",
        "Use a FIDO2 device to unlock the volume",
    ),
    option_long(
        "unlock-tpm2-device",
        "PATH",
        "Use a TPM2 device to unlock the volume",
    ),
    option_long(
        "unlock-headless",
        "",
        "Try the 'headless' unlock mechanisms in turn",
    ),
    option_group("Simple Enrollment"),
    option_long("password", "", "Enroll a user-supplied password"),
    option_long("recovery-key", "", "Enroll a recovery key"),
    option_group("PKCS#11 Enrollment"),
    option_long(
        "pkcs11-token-uri",
        "URI|auto|list",
        "Enroll a PKCS#11 security token or list them",
    ),
    option_group("FIDO2 Enrollment"),
    option_long(
        "fido2-device",
        "PATH|auto|list",
        "Enroll a FIDO2-HMAC security token or list them",
    ),
    option_long(
        "fido2-salt-file",
        "PATH",
        "Use salt from a file instead of generating one",
    ),
    option_long(
        "fido2-parameters-in-header",
        "BOOL",
        "Whether to store FIDO2 parameters in the LUKS2 header",
    ),
    option_long(
        "fido2-credential-algorithm",
        "STRING",
        "Specify COSE algorithm for FIDO2 credential",
    ),
    option_long(
        "fido2-with-client-pin",
        "BOOL",
        "Whether to require entering a PIN to unlock the volume",
    ),
    option_long(
        "fido2-with-user-presence",
        "BOOL",
        "Whether to require user presence to unlock the volume",
    ),
    option_long(
        "fido2-with-user-verification",
        "BOOL",
        "Whether to require user verification to unlock the volume",
    ),
    option_group("TPM2 Enrollment"),
    option_long(
        "tpm2-device",
        "PATH|auto|list",
        "Enroll a TPM2 device or list them",
    ),
    option_long(
        "tpm2-device-key",
        "PATH",
        "Enroll a TPM2 device using its public key",
    ),
    option_long(
        "tpm2-seal-key-handle",
        "HANDLE",
        "Specify handle of key to use for sealing",
    ),
    option_long(
        "tpm2-pcrs",
        "PCR1+PCR2+PCR3+…",
        "Specify TPM2 PCRs to seal against",
    ),
    option_long(
        "tpm2-public-key",
        "PATH",
        "Enroll signed TPM2 PCR policy against PEM public key",
    ),
    option_long(
        "tpm2-public-key-policyref",
        "STRING",
        "Enroll signed TPM2 PCR policy with the specified policy reference",
    ),
    option_long(
        "tpm2-public-key-pcrs",
        "PCR1+PCR2+PCR3+…",
        "Enroll signed TPM2 PCR policy for specified TPM2 PCRs",
    ),
    option_long(
        "tpm2-signature",
        "PATH",
        "Validate public key enrollment works with JSON signature file",
    ),
    option_long(
        "tpm2-pcrlock",
        "PATH",
        "Specify pcrlock policy to lock against",
    ),
    option_long(
        "tpm2-with-pin",
        "BOOL|direct",
        "Whether to require entering a PIN to unlock the volume. Takes a boolean or the special value \"direct\". \
         When enabled (true), Argon2id is used for PIN hardening. When \"direct\", the PIN is used directly without \
         Argon2id (compatible with older systemd versions)",
    ),
    option_long(
        "tpm2-argon2id-memory",
        "BYTES",
        "Argon2id memory cost in bytes (default: 64M)",
    ),
    option_long(
        "tpm2-argon2id-iterations",
        "NUM",
        "Argon2id iteration count (default: 8)",
    ),
    option_long(
        "tpm2-argon2id-parallelism",
        "NUM",
        "Argon2id parallelism/lane count (default: 4)",
    ),
    option_long(
        "tpm2-argon2id-iter-time",
        "TIME",
        "Target Argon2id benchmark time in seconds (default: 2s)",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

struct Args {
    context: EnrollContext,
    firstboot: bool,
    /// If there is a slot of one of these types --firstboot does nothing.
    prompt_suppress_mask: u32,
    chrome: bool,
    mute_console: bool,
}

/// The device with the LUKS2 volume that the file system at `path` is on. `ENXIO` if there is not exactly one.
fn resolve_default_node(path: &str) -> Result<String> {
    let devno = get_block_device(path)
        .map_err(|e| log_debug_errno!(e, "Failed to determine block device backing {path}"))?
        .ok_or_else(|| {
            log_debug!("File system {path} is not backed by a (single) whole block device.");
            Errno::ENXIO
        })?;
    let dev = Device::new_from_devnum('b', devno)
        .map_err(|e| log_debug_errno!(e, "Unable to access backing block device for {path}"))?;
    let dm_uuid = dev.property_value("DM_UUID").map_err(|e| match e {
        Errno::ENOENT => {
            log_debug!("Backing block device of {path} is not a DM device.");
            Errno::ENXIO
        }
        e => log_debug_errno!(
            e,
            "Unable to query DM_UUID udev property of backing block device for {path}"
        ),
    })?;
    if !dm_uuid.starts_with("CRYPT-LUKS2-") {
        log_debug!("Block device backing {path} is not a LUKS2 device.");
        return Err(Errno::ENXIO);
    }
    let origin = block_get_originating(devno, false)
        .and_then(|d| Device::new_from_devnum('b', d))
        .map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to get originating device of LUKS2 device backing {path}"
            )
        })?;
    origin.devname().map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to get device path for LUKS2 device backing {path}"
        )
    })
}

/// Rather the device of /var/ than of /: where both are not the same it is /var/ that has the data worth protecting. In
/// the initrd the file systems of the host are below /sysroot/.
fn determine_default_node() -> Result<String> {
    let candidates: &[&str] = if in_initrd() {
        &["/sysroot/var", "/sysroot"]
    } else {
        &["/var"]
    };
    for path in candidates {
        if let Ok(node) = resolve_default_node(path) {
            log_info!("No device specified, defaulting to '{node}' (backing {path}).");
            return Ok(node);
        }
    }
    Err(log_error_synthetic!(
        Errno::ENXIO,
        "Failed to automatically determine a LUKS2 block device to operate on, please specify one explicitly."
    ))
}

/// The items of a list, of which any may be empty.
fn split_list<'a>(arg: &'a str, what: &'a str) -> Result<Vec<String>> {
    let mut rest = Some(arg);
    let mut l = Vec::new();
    while let Some(word) =
        extract_first_word(&mut rest, Some(","), ExtractFlags::DONT_COALESCE_SEPARATORS)
            .map_err(|e| log_error_errno_field!(e, "Failed to parse {what} list: {arg}"))?
    {
        l.push(word);
    }
    Ok(l)
}

fn parse_wipe_slot(arg: &str, c: &mut EnrollContext) -> Result {
    if arg.is_empty() {
        c.wipe_slots_mask = 0;
        c.wipe_slots_scope = WipeScope::Explicit;
        return Ok(());
    }
    for slot in split_list(arg, "slot")? {
        match slot.as_str() {
            "all" => c.wipe_slots_scope = WipeScope::All,
            "empty" if c.wipe_slots_scope == WipeScope::All => {}
            "empty" => c.wipe_slots_scope = WipeScope::EmptyPassphrase,
            s => {
                if let Some(t) = EnrollType::from_string(s) {
                    c.wipe_slots_mask |= t.bit();
                    continue;
                }
                let n = safe_atou(s).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse slot index: {s}");
                })?;
                let n = i32::try_from(n).map_err(|_e| {
                    log_error_synthetic!(Errno::ERANGE, "Slot index out of range: {n}")
                })?;
                c.wipe_slots.push(n);
            }
        }
    }
    Ok(())
}

fn parse_prompt_suppress(arg: &str) -> Result<u32> {
    split_list(arg, "type")?.iter().try_fold(0, |mask, s| {
        let t = EnrollType::from_string(s)
            .ok_or_else(|| log_error_errno_field!(Errno::EINVAL, "Unknown slot type: {s}"))?;
        Ok(mask | t.bit())
    })
}

fn parse_with_pin(s: &str) -> Option<Tpm2WithPin> {
    match parse_boolean(s) {
        Ok(true) => Some(Tpm2WithPin::Yes),
        Ok(false) => Some(Tpm2WithPin::No),
        Err(_) => (s == "direct").then_some(Tpm2WithPin::Direct),
    }
}

/// A device by its path, `None` for "auto".
fn device(arg: &str) -> Option<String> {
    (arg != "auto").then(|| arg.to_owned())
}

fn set_unlock_type(c: &mut EnrollContext, t: UnlockType) -> Result {
    if c.unlock_type != UnlockType::Password {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Multiple unlock methods specified at once, refusing."
        ));
    }
    c.unlock_type = t;
    Ok(())
}

fn set_enroll_type(c: &mut EnrollContext, t: EnrollType) -> Result {
    if c.enroll_type.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Multiple operations specified at once, refusing."
        ));
    }
    c.enroll_type = Some(t);
    Ok(())
}

fn non_zero<T: PartialEq + Default>(value: T, what: &str) -> Result<T> {
    if value == T::default() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "{what} must be non-zero."
        ));
    }
    Ok(value)
}

/// `None` if there is nothing left to do.
#[expect(clippy::too_many_lines, reason = "one arm for each option, as in C")]
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut c = EnrollContext {
        // The benchmark finds out about the rest.
        tpm2_argon2id_params: Argon2IdParameters {
            lanes: cpus_online().map_or(ARGON2ID_PARAMETERS_DEFAULT.lanes, |n| n as u32),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut firstboot = false;
    let mut prompt_suppress_mask = 0;
    let (mut chrome, mut mute_console) = (true, false);
    let mut pager_flags = PagerFlags::empty();
    let mut public_key_pcr_mask = None;
    let mut auto_pcrlock = true;
    let mut with_pin = None;

    let mut opts = CLI.option_parser(argv);
    while let Some(o) = opts.option_parse()? {
        let arg = || opts.arg().to_owned();
        match o {
            "help" => return CLI.command_print_help(Some(pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => pager_flags |= PagerFlags::DISABLE,
            "list-devices" => {
                let flags = BlockDevListFlags::SHOW_SYMLINKS | BlockDevListFlags::REQUIRE_LUKS;
                return blockdev_list_print(flags).map(|()| None);
            }
            "wipe-slot" => parse_wipe_slot(&arg(), &mut c)?,
            "firstboot" => firstboot = true,
            "prompt-suppress" => prompt_suppress_mask |= parse_prompt_suppress(&arg())?,
            "chrome" => chrome = parse_boolean_argument("--chrome=", Some(&arg()))?,
            "mute-console" => {
                mute_console = parse_boolean_argument("--mute-console=", Some(&arg()))?
            }

            "unlock-empty" => set_unlock_type(&mut c, UnlockType::Empty)?,
            "unlock-key-file" => {
                set_unlock_type(&mut c, UnlockType::Keyfile)?;
                c.unlock_keyfile = parse_path_argument(&arg(), true)?;
            }
            "unlock-fido2-device" => {
                set_unlock_type(&mut c, UnlockType::Fido2)?;
                c.unlock_fido2_device = device(&arg());
            }
            "unlock-tpm2-device" => {
                set_unlock_type(&mut c, UnlockType::Tpm2)?;
                c.unlock_tpm2_device = device(&arg());
            }
            "unlock-headless" => set_unlock_type(&mut c, UnlockType::Headless)?,

            "password" => set_enroll_type(&mut c, EnrollType::Password)?,
            "recovery-key" => set_enroll_type(&mut c, EnrollType::Recovery)?,

            "pkcs11-token-uri" => {
                let uri = arg();
                if uri == "list" {
                    return pkcs11_list_tokens().map(|()| None);
                }
                set_enroll_type(&mut c, EnrollType::Pkcs11)?;
                c.pkcs11_token_uri = Some(if uri == "auto" {
                    pkcs11_find_token_auto()?
                } else if pkcs11_uri_valid(&uri) {
                    uri
                } else {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Not a valid PKCS#11 URI: {uri}"
                    ));
                });
            }

            "fido2-device" => {
                if opts.arg() == "list" {
                    return fido2_list_devices().map(|()| None);
                }
                set_enroll_type(&mut c, EnrollType::Fido2)?;
                c.fido2_device = device(&arg());
            }
            "fido2-salt-file" => c.fido2_salt_file = parse_path_argument(&arg(), true)?,
            "fido2-parameters-in-header" => {
                c.fido2_parameters_in_header =
                    parse_boolean_argument("--fido2-parameters-in-header=", Some(&arg()))?;
            }
            "fido2-credential-algorithm" => {
                let alg = parse_fido2_algorithm(&arg()).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse COSE algorithm: {}", arg());
                })?;
                c.fido2_cred_alg = Some(alg);
            }
            "fido2-with-client-pin" => {
                c.fido2_lock_with.client_pin =
                    parse_boolean_argument("--fido2-with-client-pin=", Some(&arg()))?;
            }
            "fido2-with-user-presence" => {
                c.fido2_lock_with.user_presence =
                    parse_boolean_argument("--fido2-with-user-presence=", Some(&arg()))?;
            }
            "fido2-with-user-verification" => {
                c.fido2_lock_with.user_verification =
                    parse_boolean_argument("--fido2-with-user-verification=", Some(&arg()))?;
            }

            "tpm2-device" => {
                if opts.arg() == "list" {
                    return tpm2_list_devices(true, false).map(|()| None);
                }
                set_enroll_type(&mut c, EnrollType::Tpm2)?;
                c.tpm2_device = device(&arg());
            }
            "tpm2-device-key" => {
                set_enroll_type(&mut c, EnrollType::Tpm2)?;
                c.tpm2_device_key = parse_path_argument(&arg(), false)?;
            }
            "tpm2-seal-key-handle" => {
                c.tpm2_seal_key_handle = safe_atou_full(&arg(), 16).map_err(|e| {
                    log_error_errno!(e, "Could not parse TPM2 seal key handle index '{}'", arg())
                })?;
            }
            "tpm2-pcrs" => tpm2_parse_pcr_argument_append(&arg(), &mut c.tpm2_hash_pcr_values)?,
            "tpm2-public-key" => {
                // An empty one turns the search off.
                c.tpm2_load_public_key = !opts.arg().is_empty();
                c.tpm2_public_key = parse_path_argument(&arg(), false)?;
            }
            "tpm2-public-key-policyref" => c.tpm2_public_key_policyref = Some(arg()),
            "tpm2-public-key-pcrs" => {
                tpm2_parse_pcr_argument_to_mask(&arg(), &mut public_key_pcr_mask)?
            }
            "tpm2-signature" => c.tpm2_signature = parse_path_argument(&arg(), false)?,
            "tpm2-pcrlock" => {
                c.tpm2_pcrlock = parse_path_argument(&arg(), false)?;
                auto_pcrlock = false;
            }
            "tpm2-with-pin" => {
                with_pin = Some(parse_with_pin(&arg()).ok_or_else(|| {
                    log_error_errno_field!(
                        Errno::EINVAL,
                        "Failed to parse --tpm2-with-pin=: {}",
                        arg()
                    )
                })?);
            }
            "tpm2-argon2id-memory" => {
                let mem = parse_size(&arg(), 1024).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --tpm2-argon2id-memory=: {}", arg());
                })?;
                c.tpm2_argon2id_params.memcost_bytes = non_zero(mem, "Argon2id memory")?;
            }
            "tpm2-argon2id-iterations" => {
                let n = safe_atou(&arg()).inspect_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse --tpm2-argon2id-iterations=: {}",
                        arg()
                    );
                })?;
                c.tpm2_argon2id_params.iterations = non_zero(n, "Argon2id iterations")?;
            }
            "tpm2-argon2id-parallelism" => {
                let n = safe_atou(&arg()).inspect_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse --tpm2-argon2id-parallelism=: {}",
                        arg()
                    );
                })?;
                c.tpm2_argon2id_params.lanes = non_zero(n, "Argon2id parallelism")?;
            }
            "tpm2-argon2id-iter-time" => {
                let t = parse_sec(&arg()).inspect_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse --tpm2-argon2id-iter-time=: {}",
                        arg()
                    );
                })?;
                c.tpm2_argon2id_iter_time = Some(non_zero(t, "Target time")?);
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    let args = opts.args();
    if args.len() > 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Too many arguments, refusing."
        ));
    }
    if firstboot {
        if c.enroll_type.is_some() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "--firstboot may not be combined with an explicit enrollment type, refusing."
            ));
        }
        if c.wipe_requested() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "--firstboot may not be combined with --wipe-slot=, refusing."
            ));
        }
    } else if prompt_suppress_mask != 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--prompt-suppress= is only useful together with --firstboot, refusing."
        ));
    }

    c.node = match args.first() {
        Some(node) => parse_path_argument(node, false)?.unwrap_or_default(),
        None if !c.wipe_requested() => determine_default_node()?,
        None => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Wiping requested and no block device node specified, refusing."
            ));
        }
    };

    if c.enroll_type == Some(EnrollType::Fido2) {
        verify_fido2(&mut c)?;
    }
    if c.enroll_type == Some(EnrollType::Tpm2) {
        if auto_pcrlock {
            match tpm2_pcrlock_search_file(None) {
                Ok((_, path)) => {
                    log_info!("Automatically using pcrlock policy '{path}'.");
                    c.tpm2_pcrlock = Some(path);
                }
                Err(Errno::ENOENT) => {}
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Search for pcrlock.json failed, assuming it does not exist"
                    );
                }
            }
        }
        c.tpm2_public_key_pcr_mask = public_key_pcr_mask.unwrap_or(1 << TPM2_PCR_KERNEL_BOOT);
        if c.tpm2_hash_pcr_values.is_empty()
            && matches!(with_pin, None | Some(Tpm2WithPin::No))
            && c.tpm2_public_key_pcr_mask == 0
            && c.tpm2_pcrlock.is_none()
        {
            log_notice!(
                "Notice: enrolling TPM2 with an empty policy, i.e. without any state or access restrictions.\n\
                 Use --tpm2-public-key=, --tpm2-pcrlock=, --tpm2-with-pin= or --tpm2-pcrs= to enable one or more restrictions."
            );
        }
    }

    c.tpm2_pin = with_pin.unwrap_or(Tpm2WithPin::No);
    if c.tpm2_pin == Tpm2WithPin::Yes && !dlopen_libcrypto_has_argon2id() {
        log_warning!(
            "Argon2id not supported by libcrypto (OpenSSL >= 3.2 required), falling back to direct PIN mode."
        );
        c.tpm2_pin = Tpm2WithPin::Direct;
    }
    Ok(Some(Args {
        context: c,
        firstboot,
        prompt_suppress_mask,
        chrome,
        mute_console,
    }))
}

fn verify_fido2(c: &mut EnrollContext) -> Result {
    if c.unlock_type == UnlockType::Fido2
        && (c.fido2_device.is_none() || c.unlock_fido2_device.is_none())
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "When both enrolling and unlocking with FIDO2 tokens, automatic discovery is unsupported. \
             Please specify device paths for enrolling and unlocking respectively."
        ));
    }
    if !c.fido2_parameters_in_header && c.fido2_salt_file.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "FIDO2 parameters' storage in the LUKS2 header was disabled, but no salt file provided, refusing."
        ));
    }
    if c.fido2_device.is_none() {
        c.fido2_device = Some(fido2_find_device_auto()?);
    }
    Ok(())
}

/// Refuses volumes of systemd-homed: the tokens in the user record would no longer be those of the volume.
fn check_for_homed(cd: &CryptDevice) -> Result {
    for token in 0..cd.token_max(CRYPT_LUKS2) {
        match cryptsetup_get_token_as_json(cd, token, Some("systemd-homed")) {
            Err(e) if errno_is_cryptsetup_token_skip(e) => {}
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to read JSON token data off disk"
                ));
            }
            Ok(_) => {
                return Err(log_error_synthetic!(
                    Errno::EHOSTDOWN,
                    "LUKS2 volume is managed by systemd-homed, please use homectl to enroll tokens."
                ));
            }
        }
    }
    Ok(())
}

/// Reads the header of the volume.
fn prepare_luks(c: &EnrollContext) -> Result<CryptDevice> {
    let cd = CryptDevice::init(&c.node)
        .map_err(|e| log_error_errno!(e, "Failed to allocate libcryptsetup context"))?;
    cd.load(CRYPT_LUKS2)
        .map_err(|e| log_error_errno!(e, "Failed to load LUKS2 superblock of {}", c.node))?;
    check_for_homed(&cd)?;
    Ok(cd)
}

/// Reads the header, and gets the volume key.
fn unlock_luks(c: &EnrollContext) -> Result<(CryptDevice, Erased)> {
    let cd = prepare_luks(c)?;
    cd.volume_key_size()
        .inspect_err(|_| log_error!("Failed to determine LUKS volume key size"))?;
    let (_, key) = match c.unlock_type {
        UnlockType::Empty => load_volume_key_empty(&cd),
        UnlockType::Password => load_volume_key_password(c, &cd),
        UnlockType::Keyfile => load_volume_key_keyfile(c, &cd),
        UnlockType::Fido2 => load_volume_key_fido2(c, &cd),
        UnlockType::Tpm2 => load_volume_key_tpm2(c, &cd),
        UnlockType::Headless if tpm2_is_mostly_supported() => {
            log_info!("TPM2 support available, trying unlocking via TPM2…");
            load_volume_key_tpm2(c, &cd).or_else(|_| {
                log_info!("TPM2 unlocking didn't work, trying unlocking via empty password…");
                load_volume_key_empty(&cd)
            })
        }
        UnlockType::Headless => {
            log_info!("TPM2 support not available, trying unlocking via empty password…");
            load_volume_key_empty(&cd)
        }
    }?;
    Ok((cd, key))
}

/// Returns the slot, and for `EnrollType::Recovery` the key.
fn enroll_now(
    c: &EnrollContext,
    cd: &CryptDevice,
    volume_key: &[u8],
) -> Result<(i32, Option<Erased>)> {
    let slot = match c.enroll_type.ok_or(Errno::EINVAL)? {
        EnrollType::Password => enroll_password(c, cd, volume_key)?,
        EnrollType::Recovery => {
            return enroll_recovery(c, cd, volume_key).map(|(slot, key)| (slot, Some(key)));
        }
        EnrollType::Pkcs11 => enroll_pkcs11(c, cd, volume_key)?,
        EnrollType::Fido2 => enroll_fido2(c, cd, volume_key)?,
        EnrollType::Tpm2 => {
            let (slot, slot_to_wipe) = enroll_tpm2(c, cd, volume_key)?;
            // This has nothing to do with what the user selected for wiping.
            if let Some(old) = slot_to_wipe {
                wipe_slots(
                    &EnrollContext {
                        wipe_slots: vec![old],
                        ..Default::default()
                    },
                    cd,
                )?;
            }
            slot
        }
    };
    Ok((slot, None))
}

const ARGON2ID_BENCHMARK_DEFAULT_TARGET: Usec = 2000 * USEC_PER_MSEC;
const ARGON2ID_BENCHMARK_MAX_ATTEMPTS: u32 = 8;
const ARGON2ID_BENCHMARK_MIN_MEMORY: u64 = 64 * 1024 * 1024;
const ARGON2ID_BENCHMARK_MIN: Usec = 250 * USEC_PER_MSEC;

fn argon2id_benchmark_once(p: &Argon2IdParameters) -> Result<Usec> {
    let start = now(libc::CLOCK_MONOTONIC);
    kdf_argon2id_derive(b"benchmark", b"benchmark-salt", p, 64)?;
    Ok(now(libc::CLOCK_MONOTONIC) - start)
}

/// Chooses memory and iterations so that it takes about `target_time`, except for what is not 0 already.
fn argon2id_parameters_benchmark(p: &mut Argon2IdParameters, target_time: Usec) {
    let (mem_fixed, iter_fixed) = (p.memcost_bytes > 0, p.iterations > 0);
    if mem_fixed && iter_fixed {
        return;
    }
    let target_ms = (target_time / USEC_PER_MSEC).max(1);
    let max_mem = if mem_fixed {
        p.memcost_bytes
    } else {
        match physical_memory_scale(1, 2) {
            0 | u64::MAX => ARGON2ID_PARAMETERS_DEFAULT.memcost_bytes,
            m => m,
        }
    };
    let mut t = Argon2IdParameters {
        memcost_bytes: if mem_fixed {
            p.memcost_bytes
        } else {
            ARGON2ID_BENCHMARK_MIN_MEMORY.min(max_mem)
        },
        iterations: if iter_fixed { p.iterations } else { 2 },
        lanes: p.lanes,
    };
    let scale = |v: u64, ms: u64| {
        (u128::from(v) * u128::from(target_ms) / u128::from(ms)).min(u64::MAX.into()) as u64
    };

    // First something that takes long enough to be measured.
    let mut elapsed;
    loop {
        let r = argon2id_benchmark_once(&t);
        log_debug!(
            "Benchmarking Argon2id with {} memory, {} iterations, {} lanes…",
            t.memcost_bytes,
            t.iterations,
            t.lanes
        );
        match r {
            Ok(e) => elapsed = e,
            Err(e) => {
                log_debug_errno!(e, "Argon2id benchmark failed, using default parameters");
                *p = ARGON2ID_PARAMETERS_DEFAULT;
                return;
            }
        }
        if elapsed >= ARGON2ID_BENCHMARK_MIN {
            break;
        }
        if !mem_fixed && t.memcost_bytes < max_mem {
            t.memcost_bytes = t.memcost_bytes.saturating_mul(2).min(max_mem);
        } else if !iter_fixed && t.iterations < u32::MAX / 2 {
            t.iterations = t.iterations.saturating_mul(2).min(u32::MAX / 2);
        } else {
            break;
        }
    }

    for _ in 0..ARGON2ID_BENCHMARK_MAX_ATTEMPTS {
        match argon2id_benchmark_once(&t) {
            Ok(e) => elapsed = e,
            Err(e) => {
                log_debug_errno!(e, "Argon2id fine-tuning failed, keeping coarse parameters");
                break;
            }
        }
        let ms = (elapsed / USEC_PER_MSEC).max(1);
        if (target_ms * 95 / 100..=target_ms * 110 / 100).contains(&ms) {
            break;
        }
        let mut new = t;
        let iterations = scale(t.iterations.into(), ms).min(u32::MAX.into()) as u32;
        if ms < target_ms {
            if !mem_fixed {
                new.memcost_bytes = scale(t.memcost_bytes, ms).min(max_mem);
            }
            if !iter_fixed && (mem_fixed || new.memcost_bytes >= max_mem) {
                new.iterations = iterations;
            }
        } else {
            if !iter_fixed {
                new.iterations = iterations.max(2);
            }
            if !mem_fixed && (iter_fixed || new.iterations <= 2) {
                new.memcost_bytes = scale(t.memcost_bytes, ms).max(ARGON2ID_BENCHMARK_MIN_MEMORY);
            }
        }
        if new == t {
            break;
        }
        t = new;
    }

    *p = t;
    log_notice!(
        "Argon2id benchmark: {} iterations, {} MiB, {} lanes, ~{}ms.",
        p.iterations,
        p.memcost_bytes / 1024 / 1024,
        p.lanes,
        if elapsed > 0 {
            elapsed / USEC_PER_MSEC
        } else {
            target_ms
        }
    );
}

fn enroll_and_wipe(c: &mut EnrollContext) -> Result {
    let (cd, volume_key) = unlock_luks(c)?;
    if c.enroll_type == Some(EnrollType::Tpm2) && c.tpm2_pin == Tpm2WithPin::Yes {
        let target = c
            .tpm2_argon2id_iter_time
            .unwrap_or(ARGON2ID_BENCHMARK_DEFAULT_TARGET);
        argon2id_parameters_benchmark(&mut c.tpm2_argon2id_params, target);
    }
    let (slot, _) = enroll_now(c, &cd, &volume_key)?;
    c.wipe_except_slot = Some(slot);
    wipe_slots(c, &cd).map(drop)
}

/// Removes the bars of the wizard at the end, however that comes.
struct HideChrome;

impl Drop for HideChrome {
    fn drop(&mut self) {
        chrome_hide();
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    // Keys should not get to the swap device.
    let _ = safe_mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE | libc::MCL_ONFAULT);

    if invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?
    {
        return cryptenroll_varlink_server().map(|()| 0);
    }
    let Some(Args {
        mut context,
        firstboot,
        prompt_suppress_mask,
        chrome,
        mute_console,
    }) = parse_argv(argv)?
    else {
        return Ok(0);
    };
    dlopen_cryptsetup(LOG_ERR)?;

    if firstboot {
        let _hide = HideChrome;
        let Some(_muted) =
            cryptenroll_run_interactive(&mut context, prompt_suppress_mask, chrome, mute_console)?
        else {
            return Ok(0);
        };
        let r = enroll_and_wipe(&mut context);
        any_key_to_proceed();
        return r.map(|()| 0);
    }
    if context.enroll_type.is_none() {
        let cd = prepare_luks(&context)?;
        if context.wipe_requested() {
            wipe_slots(&context, &cd)?;
        } else {
            list_enrolled(&cd)?;
        }
        return Ok(0);
    }
    enroll_and_wipe(&mut context).map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wipe_selection() {
        let mut c = EnrollContext::default();
        parse_wipe_slot("3,tpm2,password,empty", &mut c).unwrap();
        assert_eq!(c.wipe_slots, [3]);
        assert_eq!(
            c.wipe_slots_mask,
            EnrollType::Tpm2.bit() | EnrollType::Password.bit()
        );
        assert_eq!(c.wipe_slots_scope, WipeScope::EmptyPassphrase);
        // "all" wins in any order.
        parse_wipe_slot("all,empty", &mut c).unwrap();
        assert_eq!(c.wipe_slots_scope, WipeScope::All);
        // Slots stay selected, as upstream does it.
        parse_wipe_slot("", &mut c).unwrap();
        assert_eq!(
            (c.wipe_slots.len(), c.wipe_slots_mask, c.wipe_slots_scope),
            (1, 0, WipeScope::Explicit)
        );
        for bad in ["x", "1,,2", "-1", "4294967295"] {
            assert!(parse_wipe_slot(bad, &mut c).is_err(), "{bad}");
        }
    }

    #[test]
    fn benchmark_keeps_what_is_given() {
        let mut p = Argon2IdParameters {
            memcost_bytes: 1 << 20,
            iterations: 1,
            lanes: 1,
        };
        let before = p;
        argon2id_parameters_benchmark(&mut p, USEC_PER_MSEC);
        assert_eq!(p, before);
        p.iterations = 0;
        argon2id_parameters_benchmark(&mut p, USEC_PER_MSEC);
        assert_eq!(
            (p.memcost_bytes, p.lanes),
            (before.memcost_bytes, before.lanes)
        );
        assert!(p.iterations > 0);
    }
}
