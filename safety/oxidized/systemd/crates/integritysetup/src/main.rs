//! systemd-integritysetup: `src/integritysetup/integritysetup.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcryptsetup.so.12";
}

mod integrity_util;

use std::ffi::OsString;
use std::process::ExitCode;

use nix::fcntl::AT_FDCWD;
use nix::sys::stat::{Mode, umask};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::log::LOG_ERR;
use sd_basic::memory_util::Erased;
use sd_basic::path_util::{filename_is_valid, path_is_absolute};
use sd_basic::time::USEC_PER_SEC;
use sd_basic::{Errno, Result, log_error_errno, log_info};
use sd_shared::cryptsetup_util::{CryptDevice, dlopen_cryptsetup, mangle_none};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;

use crate::integrity_util::{IntegrityAlgorithm, IntegrityOptions, parse_integrity_options};

/// What dm-integrity takes
const DM_MAX_KEY_SIZE: usize = 4096;

/// What the kernel calls it
fn dm_integrity_algorithm_to_string(a: IntegrityAlgorithm) -> &'static str {
    use IntegrityAlgorithm as A;
    match a {
        A::HmacSha256 => "hmac(sha256)",
        A::HmacSha512 => "hmac(sha512)",
        A::PhmacSha256 => "phmac(sha256)",
        A::PhmacSha512 => "phmac(sha512)",
        A::Crc32 | A::Crc32c | A::Xxhash64 | A::Sha1 | A::Sha256 => a.as_str(),
    }
}

fn load_key_file(key_file: &str) -> Result<Erased> {
    type F = ReadFullFileFlags;
    if !path_is_absolute(key_file) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "key file not absolute path: {key_file}"
        ));
    }
    let flags = F::SECURE | F::WARN_WORLD_READABLE | F::CONNECT_SOCKET | F::FAIL_WHEN_LARGER;
    read_full_file_full(AT_FDCWD, key_file, None, Some(DM_MAX_KEY_SIZE), flags, None)
        .map(Erased::from)
        .map_err(|e| log_error_errno!(e, "Failed to process key file"))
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

fn verb_attach(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let (volume, device) = (argv[1].as_str(), argv[2].as_str());
    let argument = |i| mangle_none(argv.get(i).map(String::as_str));
    check_volume_name(volume)?;
    let key = argument(3).map(load_key_file).transpose()?;
    let options = argument(4).map_or(Ok(IntegrityOptions::default()), parse_integrity_options)?;

    let cd = CryptDevice::init(device)
        .map_err(|e| log_error_errno!(e, "Failed to open integrity device {device}"))?;
    if cd.is_active(volume) {
        log_info!("Volume {volume} already active.");
        return Ok(0);
    }
    let algorithm = options.algorithm.unwrap_or(if key.is_some() {
        IntegrityAlgorithm::HmacSha256
    } else {
        IntegrityAlgorithm::Crc32c
    });
    cd.load_integrity(
        options.percent,
        options.commit_time.div_ceil(USEC_PER_SEC) as u32,
        dm_integrity_algorithm_to_string(algorithm),
    )
    .map_err(|e| log_error_errno!(e, "Failed to load integrity superblock"))?;
    if let Some(data_device) = options.data_device.filter(|d| !d.is_empty()) {
        cd.set_data_device(&data_device)
            .map_err(|e| log_error_errno!(e, "Failed to add separate data device"))?;
    }
    cd.activate_by_volume_key(
        Some(volume),
        key.as_deref().unwrap_or_default(),
        options.activate_flags,
    )
    .map_err(|e| log_error_errno!(e, "Failed to set up integrity device"))?;
    Ok(0)
}

fn verb_detach(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    let volume = argv[1].as_str();
    check_volume_name(volume)?;
    let cd = match CryptDevice::init_by_name(volume) {
        Err(Errno::ENODEV) => {
            log_info!("Volume {volume} already inactive.");
            return Ok(0);
        }
        cd => cd.map_err(|e| log_error_errno!(e, "crypt_init_by_name() failed"))?,
    };
    cd.deactivate(volume)
        .map_err(|e| log_error_errno!(e, "Failed to deactivate"))?;
    Ok(0)
}

fn verb_help(_: &[String], _: usize, _: &mut ()) -> Result<i32> {
    CLI.command_print_help(None)
}

static CLI: Cli<()> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-integritysetup"],
            abstract_: "Attach or detach an integrity protected block device.",
            man_pages: &["systemd-integritysetup@.service(8)"],
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_attach,
            "attach",
            &["VOLUME DEVICE [HMAC_KEY_FILE|-] [OPTIONS]"],
            3,
            5,
            VerbFlags::empty(),
            "Attach an integrity protected block device",
        ),
        verb(
            verb_detach,
            "detach",
            &["VOLUME"],
            2,
            2,
            VerbFlags::empty(),
            "Detach an integrity protected block device",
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
    CLI.dispatch_verb(&parser.args(), &mut ())
}

fn main() -> ExitCode {
    main_function(run)
}
