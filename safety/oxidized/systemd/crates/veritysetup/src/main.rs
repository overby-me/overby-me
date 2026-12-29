//! systemd-veritysetup: `src/veritysetup/veritysetup.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcryptsetup.so.12";
}

use std::ffi::OsString;
use std::process::ExitCode;

use nix::fcntl::AT_FDCWD;
use nix::sys::stat::{Mode, umask};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::fstab_util::fstab_node_to_udev_node;
use sd_basic::hexdecoct::{unbase64mem, unhexmem};
use sd_basic::id128::sd_id128_from_string;
use sd_basic::log::LOG_ERR;
use sd_basic::parse_util::{parse_boolean, parse_size, safe_atou64};
use sd_basic::path_util::{filename_is_valid, path_is_absolute, path_is_normalized};
use sd_basic::string_util::empty_or_dash;
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, log_info, log_warning};
use sd_device::Device;
use sd_dissect::dissect_image::pcrextend_verity_now;
use sd_shared::cryptsetup_util::*;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_tpm2::tpm2_util::tpm2_nvpcr_name_is_valid;
use sd_varlink::json::FormatFlags;

#[derive(Clone, Debug, PartialEq, Eq)]
enum RootHashSignature {
    None,
    /// What udev found out about the device
    Auto,
    This(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Args {
    hash: Option<String>,
    superblock: bool,
    format: u32,
    data_block_size: u64,
    hash_block_size: u64,
    data_blocks: u64,
    hash_offset: u64,
    salt: Option<Vec<u8>>,
    /// Of a salt that the library makes up
    salt_size: u32,
    uuid: Option<String>,
    activate_flags: u32,
    fec_what: Option<String>,
    fec_offset: u64,
    fec_roots: u32,
    root_hash_signature: RootHashSignature,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            hash: None,
            superblock: true,
            format: 1,
            data_block_size: 4096,
            hash_block_size: 4096,
            data_blocks: 0,
            hash_offset: 0,
            salt: None,
            salt_size: 32,
            uuid: None,
            activate_flags: CRYPT_ACTIVATE_READONLY,
            fec_what: None,
            fec_offset: 0,
            fec_roots: 2,
            root_hash_signature: RootHashSignature::None,
        }
    }
}

/// `None` if it is something else.
fn parse_roothashsig_option(option: &str) -> Result<Option<RootHashSignature>> {
    let signature = if let Some(value) = option.strip_prefix("base64:") {
        unbase64mem(value)
            .map_err(|e| log_error_errno!(e, "Failed to parse root hash signature '{option}'"))?
    } else if path_is_absolute(option) {
        let flags = ReadFullFileFlags::CONNECT_SOCKET;
        read_full_file_full(AT_FDCWD, option, None, None, flags, None)
            .map_err(|e| log_error_errno!(e, "Failed to read root hash signature"))?
    } else if option == "auto" {
        return Ok(Some(RootHashSignature::Auto));
    } else {
        return Ok(None);
    };
    Ok(Some(RootHashSignature::This(signature)))
}

fn parse_block_size(t: &str) -> Result<u64> {
    let u = parse_size(t, 1024)?;
    if !(512..=512 * 1024).contains(&u) {
        return Err(Errno::ERANGE);
    }
    if !u.is_power_of_two() {
        return Err(Errno::EINVAL);
    }
    Ok(u)
}

fn parse_options(args: &mut Args, options: &str) -> Result {
    let invalid = |what: &str| log_error_synthetic!(Errno::EINVAL, "{what}");

    // Once upon a time there was an argument for the signature in this place.
    if let Some(signature) = parse_roothashsig_option(options)? {
        args.root_hash_signature = signature;
        log_warning!(
            "Usage of ROOTHASHSIG positional argument is deprecated. Please use the option root-hash-signature={options} instead."
        );
        return Ok(());
    }

    let mut rest = Some(options);
    let flags = ExtractFlags::DONT_COALESCE_SEPARATORS | ExtractFlags::UNESCAPE_SEPARATORS;
    while let Some(word) = extract_first_word(&mut rest, Some(","), flags)
        .map_err(|e| log_error_errno!(e, "Failed to parse options"))?
    {
        match word.as_str() {
            "noauto" | "auto" | "nofail" | "fail" | "_netdev" | "" => continue,
            "ignore-corruption" => args.activate_flags |= CRYPT_ACTIVATE_IGNORE_CORRUPTION,
            "restart-on-corruption" => {
                args.activate_flags |= CRYPT_ACTIVATE_RESTART_ON_CORRUPTION;
            }
            "ignore-zero-blocks" => args.activate_flags |= CRYPT_ACTIVATE_IGNORE_ZERO_BLOCKS,
            "check-at-most-once" => args.activate_flags |= CRYPT_ACTIVATE_CHECK_AT_MOST_ONCE,
            "panic-on-corruption" => args.activate_flags |= CRYPT_ACTIVATE_PANIC_ON_CORRUPTION,
            _ => parse_option_with_value(args, &word, invalid)?,
        }
    }
    Ok(())
}

fn parse_option_with_value(args: &mut Args, word: &str, invalid: impl Fn(&str) -> Errno) -> Result {
    let block_size = |val: &str| {
        parse_block_size(val).map_err(|e| log_error_errno!(e, "Failed to parse size '{word}'"))
    };
    let offset = |name: &str, val: &str| {
        let offset = parse_size(val, 1024)
            .map_err(|e| log_error_errno!(e, "Failed to parse offset '{word}'"))?;
        if offset % 512 != 0 {
            return Err(invalid(&format!(
                "{name}= expects a 512-byte aligned value."
            )));
        }
        Ok(offset)
    };
    let Some((name, val)) = word.split_once('=') else {
        log_warning!("Encountered unknown option '{word}', ignoring.");
        return Ok(());
    };
    match name {
        "superblock" => {
            args.superblock = parse_boolean(val)
                .map_err(|e| log_error_errno!(e, "Failed to parse boolean '{word}'"))?;
        }
        "format" => {
            args.format = match val {
                "0" => 0,
                "1" => 1,
                _ => {
                    return Err(invalid(
                        "format= expects either 0 (original Chrome OS version) or 1 (modern version).",
                    ));
                }
            };
        }
        "data-block-size" => args.data_block_size = block_size(val)?,
        "hash-block-size" => args.hash_block_size = block_size(val)?,
        "data-blocks" => {
            args.data_blocks = safe_atou64(val)
                .map_err(|e| log_error_errno!(e, "Failed to parse number '{word}'"))?;
        }
        "hash-offset" => args.hash_offset = offset(name, val)?,
        "salt" => {
            (args.salt, args.salt_size) = match val {
                "" => (None, 32),
                "-" => (None, 0),
                _ => {
                    let salt = unhexmem(val)
                        .map_err(|e| log_error_errno!(e, "Failed to parse salt '{word}'"))?;
                    let size = salt.len() as u32;
                    (Some(salt), size)
                }
            };
        }
        "uuid" => {
            sd_id128_from_string(val)
                .map_err(|e| log_error_errno!(e, "Failed to parse UUID '{word}'"))?;
            args.uuid = Some(val.to_owned());
        }
        "hash" => args.hash = Some(val.to_owned()),
        "fec-device" => {
            let what = fstab_node_to_udev_node(val);
            if !path_is_absolute(&what) {
                return Err(invalid("fec-device= expects an absolute path."));
            }
            if !path_is_normalized(&what) {
                return Err(invalid("fec-device= expects an normalized path."));
            }
            args.fec_what = Some(what);
        }
        "fec-offset" => args.fec_offset = offset(name, val)?,
        "fec-roots" => {
            let u = safe_atou64(val)
                .map_err(|e| log_error_errno!(e, "Failed to parse number '{word}', ignoring"))?;
            if !(2..=24).contains(&u) {
                return Err(invalid(
                    "fec-rootfs= expects a value between 2 and 24 (including).",
                ));
            }
            args.fec_roots = u as u32;
        }
        "root-hash-signature" => {
            args.root_hash_signature = parse_roothashsig_option(val)?.ok_or_else(|| {
                invalid(
                    "root-hash-signature= expects either full path to signature file or base64 string encoding signature prefixed by base64:.",
                )
            })?;
        }
        // Upstream only checks this one. What gets measured always goes to the same place.
        "tpm2-measure-nvpcr" => {
            if !val.is_empty() && parse_boolean(val).is_err() && !tpm2_nvpcr_name_is_valid(val) {
                log_warning!("Invalid NvPCR name, ignoring: {word}");
            }
        }
        _ => log_warning!("Encountered unknown option '{word}', ignoring."),
    }
    Ok(())
}

fn check_volume_name(volume: &str) -> Result {
    if filename_is_valid(volume) {
        return Ok(());
    }
    Err(log_error_synthetic!(
        Errno::EINVAL,
        "Volume name '{volume}' is not valid."
    ))
}

fn verb_attach(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let [volume, data_device, verity_device, root_hash] = [1, 2, 3, 4].map(|i| argv[i].as_str());
    check_volume_name(volume)?;
    if let Some(options) = mangle_none(argv.get(5).map(String::as_str)) {
        parse_options(args, options).map_err(|e| log_error_errno!(e, "Failed to parse options"))?;
    }

    let device = || {
        Device::new_from_path(data_device).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to acquire udev object for data device '{data_device}'"
            )
        })
    };
    let auto_hash = empty_or_dash(root_hash) || root_hash == "auto";
    let auto_signature = args.root_hash_signature == RootHashSignature::Auto;
    let datadev = (auto_hash || auto_signature).then(device).transpose()?;
    let property = |name| {
        datadev
            .as_ref()
            .ok_or(Errno::ENOENT)
            .and_then(|d| d.property_value(name))
    };
    let root_hash = if auto_hash {
        property("ID_DISSECT_PART_ROOTHASH").map_err(|e| {
            log_error_errno_field!(
                e,
                "No root hash specified, and device doesn't carry ID_DISSECT_PART_ROOTHASH property, cannot determine root hash."
            )
        })?
    } else {
        root_hash.to_owned()
    };
    let root_hash =
        unhexmem(&root_hash).map_err(|e| log_error_errno!(e, "Failed to parse root hash"))?;
    let signature = match &args.root_hash_signature {
        RootHashSignature::None => Vec::new(),
        RootHashSignature::This(s) => s.clone(),
        RootHashSignature::Auto => {
            let t = property("ID_DISSECT_PART_ROOTHASH_SIG").map_err(|e| {
                log_error_errno_field!(
                    e,
                    "Automatic root hash signature pick up requested, and device doesn't carry ID_DISSECT_PART_ROOTHASH_SIG property, cannot determine root hash signature."
                )
            })?;
            unbase64mem(t).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to decode root hash signature data from udev data device"
                )
            })?
        }
    };

    let cd = CryptDevice::init(verity_device)
        .map_err(|e| log_error_errno!(e, "Failed to open verity device {verity_device}"))?;
    if cd.is_active(volume) {
        log_info!("Volume {volume} already active.");
        return Ok(0);
    }

    let without_header = VerityWithoutHeader {
        hash_name: args.hash.as_deref(),
        data_device,
        salt: args.salt.as_deref(),
        salt_size: args.salt_size,
        hash_type: args.format,
        data_block_size: args.data_block_size as u32,
        hash_block_size: args.hash_block_size as u32,
        data_size: args.data_blocks,
        uuid: args.uuid.as_deref(),
    };
    cd.load_verity(
        &VerityParams {
            fec_device: args.fec_what.as_deref(),
            hash_area_offset: args.hash_offset,
            fec_area_offset: args.fec_offset,
            fec_roots: args.fec_roots,
        },
        (!args.superblock).then_some(&without_header),
    )
    .map_err(|e| {
        let what = if args.superblock { "load" } else { "format" };
        log_error_errno!(e, "Failed to {what} verity superblock")
    })?;
    cd.set_data_device(data_device)
        .map_err(|e| log_error_errno!(e, "Failed to configure data device"))?;

    let activate = || cd.activate_by_volume_key(Some(volume), &root_hash, args.activate_flags);
    let mut signed_activation = false;
    if signature.is_empty() {
        activate().map_err(|e| log_error_errno!(e, "Failed to set up verity device '{volume}'"))?;
    } else {
        match cd.activate_by_signed_key(volume, &root_hash, &signature, args.activate_flags) {
            Ok(()) => signed_activation = true,
            Err(e) => {
                let text = sd_basic::errno::strerror(e);
                log_info!(
                    "Unable to activate verity device '{volume}' with root hash signature ({text}), retrying without."
                );
                activate().map_err(|e| {
                    log_error_errno!(
                        e,
                        "Failed to activate verity device '{volume}' both with and without root hash signature"
                    )
                })?;
                log_info!(
                    "Activation of verity device '{volume}' succeeded without root hash signature."
                );
            }
        }
    }
    // The volume is there, so this must not fail.
    let _ = pcrextend_verity_now(
        volume,
        &root_hash,
        signed_activation.then_some(&signature[..]),
    );
    Ok(0)
}

fn verb_detach(argv: &[String], _: usize, _: &mut Args) -> Result<i32> {
    let volume = argv[1].as_str();
    check_volume_name(volume)?;
    let cd = match CryptDevice::init_by_name(volume) {
        Err(Errno::ENODEV) => {
            log_info!("Volume {volume} 'already' inactive.");
            return Ok(0);
        }
        cd => cd.map_err(|e| {
            log_error_errno!(e, "crypt_init_by_name() for volume '{volume}' failed")
        })?,
    };
    cd.deactivate(volume)
        .map_err(|e| log_error_errno!(e, "Failed to deactivate volume '{volume}'"))?;
    Ok(0)
}

fn verb_help(_: &[String], _: usize, _: &mut Args) -> Result<i32> {
    CLI.command_print_help(None)
}

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-veritysetup"],
            abstract_: "Attach or detach a verity-protected block device.",
            man_pages: &["systemd-veritysetup@.service(8)"],
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_attach,
            "attach",
            &["VOLUME DATADEVICE HASHDEVICE ROOTHASH [OPTIONS]"],
            5,
            6,
            VerbFlags::empty(),
            "Attach a verity-protected block device",
        ),
        verb(
            verb_detach,
            "detach",
            &["VOLUME"],
            2,
            2,
            VerbFlags::empty(),
            "Detach a verity-protected block device",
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
    options: &[HELP, VERSION, INTROSPECT_CLI],
};

fn run(argv: Vec<OsString>) -> Result<i32> {
    let mut parser = CLI.option_parser(argv);
    match parser.option_parse()? {
        None => {}
        Some("version") => {
            sd_shared::build::version();
            return Ok(0);
        }
        Some("introspect-cli") => return CLI.introspect_cli(FormatFlags::OFF),
        Some(_) => return CLI.command_print_help(None),
    }
    log_setup();
    dlopen_cryptsetup(LOG_ERR)?;
    umask(Mode::from_bits_truncate(0o022));
    CLI.dispatch_verb(&parser.args(), &mut Args::default())
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
#[path = "tests/options.rs"]
mod tests;
