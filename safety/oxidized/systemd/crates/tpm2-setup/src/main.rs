//! systemd-tpm2-setup: `src/tpm2-setup/tpm2-setup.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcrypto.so.4";
}

use std::ffi::OsString;
use std::fs::{File, Permissions, remove_file};
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::process::ExitCode;

use nix::fcntl::OFlag;
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::constants::conf_paths;
use sd_basic::exit_status::{EX_CANTCREAT, EX_CONFIG, EX_PROTOCOL, EX_UNAVAILABLE};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::read_full_file;
use sd_basic::hexdecoct::hexmem;
use sd_basic::id128::sd_id128_get_machine;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE};
use sd_basic::mkdir::mkdir_parents;
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{filename_is_valid, path_join};
use sd_basic::sd_messages::{
    SD_MESSAGE_EK_ENROLLMENT_NEEDS_AUTHORIZATION, SD_MESSAGE_SRK_ENROLLMENT_NEEDS_AUTHORIZATION,
    SD_MESSAGE_TPM_NVINDEX_EXHAUSTED, SD_MESSAGE_TPM_NVPCR_UNAUTHORIZED,
    SD_MESSAGE_TPM_NVPCR_UNSUPPORTED,
};
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile, open_tmpfile_linkable,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_info,
    log_notice, log_struct_errno, log_struct_errno_field, log_warning, log_warning_errno,
};
use sd_boot_shared::boot_entry::{BootEntryToken, boot_entry_token_ensure};
use sd_boot_shared::creds_util::get_global_boot_credentials_path;
use sd_shared::crypto_util::{
    Pkey, dlopen_libcrypto, openssl_pubkey_from_pem, openssl_pubkey_to_pem, pubkey_fingerprint,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_tpm2::tpm2_util::*;
use sd_tpm2::tss::TpmtPublic;
use sd_varlink::json::FormatFlags;

/// Without ".pem" and ".tpm2b_public"
const TPM2_SRK_PERSISTENT_PATH: &str = "/var/lib/systemd/tpm2-srk-public-key";
const TPM2_SRK_RUNTIME_PATH: &str = "/run/systemd/tpm2-srk-public-key";

#[derive(Default)]
struct Args {
    tpm2_device: Option<String>,
    early: bool,
    graceful: bool,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-tpm2-setup"],
    abstract_: "Set up the TPM2 Storage Root Key (SRK) and Endorsement Key (EK), and initialize NvPCRs.",
    man_pages: &["systemd-tpm2-setup(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("tpm2-device", "PATH", "Pick TPM2 device"),
    option_long(
        "early",
        "BOOL",
        "Store SRK public key in /run/ rather than /var/lib/",
    ),
    option_long("graceful", "", "Exit gracefully if no TPM2 device is found"),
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
            "tpm2-device" => match opts.arg() {
                "list" => return tpm2_list_devices(true, false).map(|_| None),
                "auto" => args.tpm2_device = None,
                path => args.tpm2_device = Some(path.to_owned()),
            },
            "early" => {
                let arg = opts.arg();
                args.early = parse_boolean(arg).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --early= argument: {arg}")
                })?;
            }
            "graceful" => args.graceful = true,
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
            "This program expects no argument."
        ));
    }
    Ok(Some(args))
}

struct PublicKeyData {
    pkey: Pkey,
    /// Hexadecimal
    fingerprint: String,
}

impl PublicKeyData {
    fn new(pkey: Pkey) -> Result<Self> {
        let fingerprint = pubkey_fingerprint(&pkey, "SHA256")
            .map_err(|e| log_error_errno!(e, "Failed to calculate fingerprint of public key"))?;
        Ok(Self {
            pkey,
            fingerprint: hexmem(&fingerprint),
        })
    }
}

fn load_public_key_disk(path: &str) -> Result<Option<PublicKeyData>> {
    let blob = match read_full_file(path) {
        Err(Errno::ENOENT) => {
            log_debug!("SRK public key file '{path}' does not exist.");
            return Ok(None);
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to read '{path}'"))?,
    };
    log_debug!("Loaded SRK public key from '{path}'.");
    let pkey = openssl_pubkey_from_pem(&blob)
        .map_err(|e| log_error_errno!(e, "Failed to parse SRK public key file '{path}'"))?;
    let data = PublicKeyData::new(pkey)?;
    log_debug!("Loaded SRK public key fingerprint: {}", data.fingerprint);
    Ok(Some(data))
}

fn load_public_key_tpm2(args: &Args) -> Result<(TpmtPublic, PublicKeyData)> {
    let c = tpm2_context_new_or_warn(args.tpm2_device.as_deref())?;
    let (new, srk) = tpm2_get_or_create_srk(&c, None).map_err(|e| match e {
        Errno::EDEADLK => e,
        _ => log_error_errno!(e, "Failed to get or create SRK"),
    })?;
    if new {
        log_info!("New SRK generated and stored in the TPM.");
    } else {
        log_info!("SRK already stored in the TPM.");
    }
    let pkey = tpm2_tpm2b_public_to_openssl_pkey(&srk.public).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to convert TPM2 SRK public key to OpenSSL public key"
        )
    })?;
    let data = PublicKeyData::new(pkey)?;
    log_info!("SRK fingerprint is {}.", data.fingerprint);
    Ok((srk.public, data))
}

fn save_public_key(path: &str, contents: &[u8], format: &str) -> Result {
    let _ = mkdir_parents(path, 0o755);
    let (fd, temporary) =
        open_tmpfile_linkable(path, OFlag::O_WRONLY | OFlag::O_CLOEXEC).map_err(|e| {
            log_error_errno!(e, "Failed to open SRK public key file '{path}' for writing")
        })?;
    let mut cleanup = TmpfileCleanup::new(AT_FDCWD, temporary.clone());
    let mut f = File::from(fd);
    f.write_all(contents)
        .map_err(|e| log_error_errno!(e, "Failed to write SRK public key file '{path}'."))?;
    f.set_permissions(Permissions::from_mode(0o444))
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to adjust access mode of SRK public key file '{path}' to 0444"
            )
        })?;
    let flags = LinkTmpfileFlags::SYNC | LinkTmpfileFlags::REPLACE;
    link_tmpfile(f.as_fd(), temporary.as_deref(), path, flags)
        .map_err(|e| log_error_errno!(e, "Failed to move SRK public key file to '{path}'"))?;
    cleanup.disarm();
    log_info!("SRK public key saved to '{path}' in {format} format.");
    Ok(())
}

/// Returns an exit status.
fn setup_srk(args: &Args) -> Result<i32> {
    let runtime_path = format!("{TPM2_SRK_RUNTIME_PATH}.pem");
    let persistent_path = format!("{TPM2_SRK_PERSISTENT_PATH}.pem");
    let runtime_key = load_public_key_disk(&runtime_path)?;
    let mut persistent_key = None;
    if !args.early {
        persistent_key = load_public_key_disk(&persistent_path)?;
        if let (Some(r), Some(p)) = (&runtime_key, &persistent_key)
            && r.fingerprint != p.fingerprint
        {
            // Images move from one computer to another, so this must not break anything.
            log_notice!(
                "Saved persistent SRK ({persistent_path}) and runtime SRK differ (fingerprint {} vs. {}), updating persistent SRK.",
                p.fingerprint,
                r.fingerprint
            );
            persistent_key = None;
        }
    }

    let (public, tpm2_key) = match load_public_key_tpm2(args) {
        Err(e @ Errno::EDEADLK) => {
            log_struct_errno_field!(
                LOG_INFO,
                e,
                ["MESSAGE_ID" => SD_MESSAGE_SRK_ENROLLMENT_NEEDS_AUTHORIZATION],
                "Insufficient permissions to access TPM, not generating SRK."
            );
            return Ok(EX_PROTOCOL);
        }
        r => r?,
    };

    if let Some(r) = &runtime_key {
        if r.fingerprint != tpm2_key.fingerprint {
            return Err(log_error_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Saved runtime SRK differs from TPM SRK, refusing."
            ));
        }
        if args.early {
            log_info!("SRK saved in '{runtime_path}' matches SRK in TPM2.");
            return Ok(0);
        }
    }
    if let Some(p) = &persistent_key {
        if p.fingerprint == tpm2_key.fingerprint {
            log_info!("SRK saved in '{persistent_path}' matches SRK in TPM2.");
            return Ok(0);
        }
        log_notice!(
            "Saved persistent SRK ({persistent_path}) and TPM SRK differ (fingerprint {} vs. {}), updating persistent SRK.",
            p.fingerprint,
            tpm2_key.fingerprint
        );
    }

    // These files are for the user, and for sealing without access to the TPM. We never read them otherwise.
    let base = if args.early {
        TPM2_SRK_RUNTIME_PATH
    } else {
        TPM2_SRK_PERSISTENT_PATH
    };
    let path = format!("{base}.pem");
    let pem = openssl_pubkey_to_pem(&tpm2_key.pkey)
        .map_err(|e| log_error_errno!(e, "Failed to write SRK public key file '{path}'."))?;
    save_public_key(&path, pem.as_bytes(), "PEM")?;
    save_public_key(
        &format!("{base}.tpm2b_public"),
        &tpm2_marshal_public(&public),
        "TPM2B_PUBLIC",
    )?;
    Ok(0)
}

fn cleanup_one_old_nvpcr_cred(path: &str) -> Result {
    match remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to unlink old NvPCR anchor secret credential '{path}', ignoring"
            ));
        }
        Ok(()) => log_debug!("Removed old NvPCR anchor secret credential '{path}'."),
    }
    Ok(())
}

/// Before NvPCRs had a policy, their initial value was made from a secret which was stored in these places.
fn cleanup_old_nvpcr_creds(args: &Args) -> Result {
    if args.early {
        return Ok(());
    }
    let r = cleanup_one_old_nvpcr_cred("/var/lib/systemd/nvpcr/nvpcr-anchor.cred");
    let Some(dir) = get_global_boot_credentials_path()? else {
        return Ok(());
    };
    let machine_id = sd_id128_get_machine().map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to read machine ID, not removing old NvPCR anchor secret boot credential"
        )
    })?;
    let mut entry_token = BootEntryToken::default();
    boot_entry_token_ensure(None, None, machine_id, false, &mut entry_token)?;
    let fname = format!(
        "nvpcr-anchor.{}.cred",
        entry_token.token.unwrap_or_default()
    );
    if !filename_is_valid(&fname) {
        return Err(sd_basic::log_full_synthetic!(
            LOG_DEBUG,
            Errno::ENOTRECOVERABLE,
            "'{fname}' is not a valid file name, not removing old NvPCR anchor secret boot credential."
        ));
    }
    r.and(cleanup_one_old_nvpcr_cred(&path_join(&[&dir, &fname])))
}

#[derive(Default)]
struct SetupNvPCRContext {
    n_already: usize,
    n_initialized: usize,
    n_failed: usize,
    n_skipped: usize,
    /// The less important ones do not even get tried after either of these.
    nv_space_exhausted: bool,
    nvpcr_unauthorized: bool,
}

fn setup_nvpcr_one(s: &mut SetupNvPCRContext, c: &Tpm2Context, name: &str) -> Result {
    if s.nv_space_exhausted {
        log_debug!("TPM NV index space already exhausted, skipping allocation of NvPCR '{name}'.");
        s.n_skipped += 1;
        return Ok(());
    }
    if s.nvpcr_unauthorized {
        log_debug!(
            "NvPCR initialization is not authorized in this boot, skipping allocation of NvPCR '{name}'."
        );
        s.n_skipped += 1;
        return Ok(());
    }
    match tpm2_nvpcr_initialize(c, None, name) {
        Ok(true) => s.n_initialized += 1,
        Ok(false) => s.n_already += 1,
        Err(e @ Errno::EOPNOTSUPP) => {
            s.n_failed += 1;
            return Err(log_struct_errno!(
                LOG_ERR,
                e,
                ["MESSAGE_ID" => SD_MESSAGE_TPM_NVPCR_UNSUPPORTED],
                "The TPM does not correctly support NV indexes in NT_EXTEND mode, unable to allocate NvPCR '{name}'"
            ));
        }
        Err(e @ Errno::ENOBUFS) => {
            s.nv_space_exhausted = true;
            s.n_skipped += 1;
            return Err(log_struct_errno!(
                LOG_NOTICE,
                e,
                ["MESSAGE_ID" => SD_MESSAGE_TPM_NVINDEX_EXHAUSTED],
                "The TPM's NV index space is exhausted, skipping allocation of NvPCR '{name}' and any less important ones"
            ));
        }
        Err(e @ Errno::ENOKEY) => {
            s.nvpcr_unauthorized = true;
            s.n_skipped += 1;
            return Err(log_struct_errno!(
                LOG_NOTICE,
                e,
                ["MESSAGE_ID" => SD_MESSAGE_TPM_NVPCR_UNAUTHORIZED],
                "NvPCR initialization is not authorized in this boot (no PCR public key, no signed PCR policy for NvPCR initialization, or not running in the initrd), unable to allocate NvPCR '{name}' and any others"
            ));
        }
        Err(e) => {
            s.n_failed += 1;
            return Err(log_error_errno!(e, "Failed to initialize NvPCR index"));
        }
    }
    Ok(())
}

/// Returns an exit status.
fn setup_nvpcr(args: &Args) -> Result<i32> {
    if !args.early {
        log_debug!("Skipping NvPCR setup in later boot phase.");
        return Ok(0);
    }
    let flags = ConfFilesFlags::REGULAR
        | ConfFilesFlags::BASENAME
        | ConfFilesFlags::FILTER_MASKED
        | ConfFilesFlags::TRUNCATE_SUFFIX
        | ConfFilesFlags::WARN;
    let names = conf_files_list_strv(Some(".nvpcr"), None, flags, &conf_paths("nvpcr"))
        .map_err(|e| log_error_errno!(e, "Failed to find .nvpcr files"))?;

    // The space of the TPM may not suffice for all of them, so the most important ones come first.
    let mut entries: Vec<(u64, String)> = names
        .into_iter()
        .map(|name| {
            let priority = tpm2_nvpcr_get_index(&name).map(|(_, p)| p).unwrap_or_else(|e| {
                log_warning_errno!(
                    e,
                    "Failed to read priority of NvPCR '{name}', assuming default priority {TPM2_NVPCR_PRIORITY_DEFAULT}"
                );
                TPM2_NVPCR_PRIORITY_DEFAULT
            });
            (priority, name)
        })
        .collect();
    entries.sort();

    let mut s = SetupNvPCRContext::default();
    let mut ret = Ok(());
    let mut context = None;
    for (priority, name) in &entries {
        let c = match &context {
            Some(c) => c,
            None => &*context.insert(tpm2_context_new_or_warn(args.tpm2_device.as_deref())?),
        };
        log_debug!("Setting up NvPCR '{name}' (priority {priority}).");
        ret = ret.and(setup_nvpcr_one(&mut s, c, name));
    }

    if s.nv_space_exhausted {
        log_notice!(
            "Skipped {} lowest-priority NvPCR(s) because the TPM's NV index space is exhausted, proceeding anyway.",
            s.n_skipped
        );
    }
    if s.nvpcr_unauthorized {
        log_notice!(
            "Skipped {} NvPCR(s) because NvPCR initialization is not authorized in this boot, proceeding anyway.",
            s.n_skipped
        );
    }
    if s.n_failed > 0 {
        log_warning!(
            "{} NvPCRs failed to initialize, proceeding anyway.",
            s.n_failed
        );
    }
    match (s.n_initialized, s.n_already) {
        (0, 0) if s.n_failed == 0 && s.n_skipped == 0 => {
            log_debug!("No NvPCRs defined, nothing initialized.");
        }
        (0, 0) => {}
        (0, already) => log_info!("{already} NvPCRs already initialized."),
        (n, 0) => log_info!("{n} NvPCRs initialized."),
        (n, already) => {
            log_info!("{n} NvPCRs initialized. ({already} NvPCRs were already initialized.)")
        }
    }

    // The service has these in SuccessExitStatus=.
    match ret {
        Ok(()) => Ok(0),
        Err(Errno::EOPNOTSUPP) => Ok(EX_UNAVAILABLE),
        Err(Errno::ENOBUFS) => Ok(EX_CANTCREAT),
        Err(Errno::ENOKEY) => Ok(EX_CONFIG),
        Err(e) => Err(e),
    }
}

/// Returns an exit status.
fn setup_ek(args: &Args) -> Result<i32> {
    if args.early {
        log_debug!("Skipping EK setup in early boot phase.");
        return Ok(0);
    }
    let c = tpm2_context_new_or_warn(args.tpm2_device.as_deref())?;
    match tpm2_get_or_create_ek(&c, None) {
        Err(e @ Errno::EDEADLK) => {
            log_struct_errno_field!(
                LOG_INFO,
                e,
                ["MESSAGE_ID" => SD_MESSAGE_EK_ENROLLMENT_NEEDS_AUTHORIZATION],
                "Insufficient permissions to access TPM, not generating EK."
            );
            Ok(EX_PROTOCOL)
        }
        // There is no valid certificate.
        Err(Errno::EOPNOTSUPP) => Ok(EX_UNAVAILABLE),
        r => r.map(|_| 0),
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    if args.graceful && !tpm2_is_mostly_supported() {
        log_notice!("No complete TPM2 support detected, exiting gracefully.");
        return Ok(0);
    }
    dlopen_libcrypto(LOG_ERR)?;
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o022));
    let _ = cleanup_old_nvpcr_creds(&args);

    // All of them run. An error counts more than an exit status that stands for something expected.
    let statuses = [setup_srk(&args), setup_nvpcr(&args), setup_ek(&args)];
    if let Some(e) = statuses.iter().find_map(|r| r.err()) {
        return Err(e);
    }
    Ok(statuses
        .into_iter()
        .flatten()
        .find(|s| *s != 0)
        .unwrap_or(0))
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
