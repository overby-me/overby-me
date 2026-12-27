//! systemd-report-sign-plain: `src/report/report-sign-plain.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcrypto.so.4";
}

mod varlink_service;

use std::ffi::OsString;
use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd};
use std::process::ExitCode;

use nix::fcntl::{AT_FDCWD, OFlag, renameat};
use nix::sys::stat::{Mode, fchmod, fstat};
use nix::unistd::fsync;
use sd_basic::errno::errno_of;
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::fs_util::{XOpenFlags, rename_noreplace, xopenat, xopenat_lock_full};
use sd_basic::lock_util::LockType;
use sd_basic::log::LOG_ERR;
use sd_basic::stat_util::stat_verify_regular;
use sd_basic::tmpfile_util::{TmpfileCleanup, fopen_temporary_at};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info};
use sd_shared::crypto_util::{
    PrivateKey, digest_and_sign, dlopen_libcrypto, openssl_pubkey_to_pem,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::metrics::{
    MetricFamily, MetricFamilyType, metric_build_send, metrics_method_describe, metrics_method_list,
};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::interfaces::varlink_io_systemd_metrics::VL_INTERFACE_IO_SYSTEMD_METRICS;
use sd_varlink::interfaces::varlink_io_systemd_report_signer::VL_INTERFACE_IO_SYSTEMD_REPORT_SIGNER;
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, Value, VariantType};
use sd_varlink::varlink_util::{varlink_check_privileged_peer, varlink_server_new};
use sd_varlink::{Link, MethodFlags, Server, ServerFlags};

const REPORT_SIGN_PLAIN_DIR: &str = "/var/lib/systemd/report.sign.plain";
const REPORT_SIGN_PLAIN_PRIVATE_KEY: &str = "local.private";
const REPORT_SIGN_PLAIN_PUBLIC_KEY: &str = "local.public";

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-report-sign-plain"],
        abstract_: "Sign system reports with a local software key.",
        man_pages: &["systemd-report-sign-plain@.service(8)"],
        ..CommandDescription::EMPTY
    })],
    options: varlink_service::OPTIONS,
};

fn load_key(dir_fd: BorrowedFd<'_>) -> Result<Option<PrivateKey>> {
    let path = format!("{REPORT_SIGN_PLAIN_DIR}/{REPORT_SIGN_PLAIN_PRIVATE_KEY}");
    let fd = match xopenat(
        dir_fd,
        REPORT_SIGN_PLAIN_PRIVATE_KEY,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
    ) {
        Err(Errno::ENOENT) => return Ok(None),
        r => r.map_err(|e| log_error_errno!(e, "Failed to open private key file '{path}'"))?,
    };
    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat private key file"))?;
    stat_verify_regular(&st)
        .map_err(|e| log_error_errno!(e, "Private key file is not a regular file"))?;
    if st.st_uid != 0 || st.st_mode & 0o077 != 0 {
        return Err(log_error_synthetic!(
            Errno::EPERM,
            "Private key file '{path}' is accessible by more than the root user, refusing."
        ));
    }
    let pkey = read_full_file_full(fd.as_fd(), "", None, None, ReadFullFileFlags::SECURE, None)
        .and_then(|pem| PrivateKey::from_pem(&pem));
    let Ok(Some(pkey)) = pkey else {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Failed to load private key from '{path}'."
        ));
    };
    log_debug!("Successfully loaded private key from '{path}'.");
    Ok(Some(pkey))
}

fn write_key_file(
    dir_fd: BorrowedFd<'_>,
    pem: &[u8],
    private_key: bool,
    name: &str,
    mode: u32,
) -> Result {
    let path = format!("{REPORT_SIGN_PLAIN_DIR}/{name}");
    let (mut f, temp) = fopen_temporary_at(dir_fd, name)
        .map_err(|e| log_error_errno!(e, "Failed to open key file '{path}' for writing"))?;
    let mut cleanup = TmpfileCleanup::new(dir_fd, Some(temp.clone()));
    let failed = |e: std::io::Error| log_error_errno!(errno_of(&e), "Failed to write key file");
    f.write_all(pem).map_err(failed)?;
    fchmod(&f, Mode::from_bits_truncate(mode))
        .map_err(|e| log_error_errno!(e, "Failed to adjust key file access mode"))?;
    f.sync_all().map_err(failed)?;
    // A private key that exists must never be destroyed. The public one can be made from it.
    let r = if private_key {
        rename_noreplace(dir_fd, &temp, dir_fd, name)
    } else {
        renameat(dir_fd, temp.as_str(), dir_fd, name)
    };
    r.map_err(|e| match e {
        Errno::EEXIST if private_key => log_full_errno_field!(
            LOG_ERR,
            e,
            "Private key file '{path}' appeared while generating a new one, refusing to overwrite it."
        ),
        e => log_error_errno!(e, "Failed to move key file '{path}' into place"),
    })?;
    cleanup.disarm();
    Ok(())
}

fn generate_key(dir_fd: BorrowedFd<'_>) -> Result<PrivateKey> {
    log_info!("Generating Ed25519 key pair for signing reports.");
    let pkey = PrivateKey::generate_ed25519()?;
    log_info!("Successfully generated Ed25519 key pair.");

    let failed = |what: &'static str| {
        move |_| log_error_synthetic!(Errno::EIO, "Failed to write {what} key.")
    };
    let pem = pkey.to_pem().map_err(failed("private"))?;
    write_key_file(dir_fd, &pem, true, REPORT_SIGN_PLAIN_PRIVATE_KEY, 0o400)?;
    let pem = openssl_pubkey_to_pem(&pkey).map_err(failed("public"))?;
    write_key_file(
        dir_fd,
        pem.as_bytes(),
        false,
        REPORT_SIGN_PLAIN_PUBLIC_KEY,
        0o444,
    )?;
    fsync(dir_fd)
        .map_err(|e| log_error_errno!(e, "Failed to sync directory '{REPORT_SIGN_PLAIN_DIR}'"))?;
    Ok(pkey)
}

/// Loads the key, and makes one if there is none yet.
fn acquire_key() -> Result<PrivateKey> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_CREAT;
    let dir_fd = xopenat_lock_full(
        AT_FDCWD,
        REPORT_SIGN_PLAIN_DIR,
        flags,
        XOpenFlags::empty(),
        0o700,
        LockType::Bsd,
        libc::LOCK_EX,
    )
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to open and lock directory '{REPORT_SIGN_PLAIN_DIR}'"
        )
    })?;
    match load_key(dir_fd.as_fd())? {
        Some(pkey) => Ok(pkey),
        None => generate_key(dir_fd.as_fd()),
    }
}

fn public_key(pkey: &PrivateKey) -> Result<String> {
    openssl_pubkey_to_pem(pkey).map_err(|e| log_error_errno!(e, "Failed to extract public key"))
}

/// The key signs the digest as it is, whatever it was made with.
static SIGN_DISPATCH_TABLE: &[DispatchField<Vec<u8>>] = &[
    DispatchField {
        name: "digest",
        field_type: Some(VariantType::String),
        callback: Some(json::dispatch_unhex),
        flags: DispatchFlags::MANDATORY,
    },
    DispatchField {
        name: "algorithm",
        field_type: Some(VariantType::String),
        callback: None,
        flags: DispatchFlags::MANDATORY,
    },
];

fn vl_method_sign(_: &mut (), link: &Link<()>, parameters: &Value, _: MethodFlags) -> Result {
    varlink_check_privileged_peer(link)?;
    let mut digest = Vec::new();
    link.dispatch(parameters, SIGN_DISPATCH_TABLE, &mut digest)?;
    if digest.is_empty() {
        return link.error_invalid_parameter_name("digest");
    }

    let pkey = acquire_key()?;
    let signature = digest_and_sign(None, &pkey, &digest)
        .map_err(|e| log_error_errno!(e, "Failed to sign digest"))?;
    let data = Builder::new()
        .base64("signature", &signature)
        .string("key", public_key(&pkey)?.as_str())
        .build();
    link.reply(Builder::new().pair("data", Value::Array(vec![data])))
}

fn public_key_generate(mf: &MetricFamily<(), ()>, link: &Link<()>, _: &mut ()) -> Result {
    metric_build_send(mf, link, None, public_key(&acquire_key()?)?, None)
}

static FAMILIES: &[MetricFamily<(), ()>] = &[MetricFamily {
    name: "io.systemd.Report.SignPlain.PublicKey",
    description: "PEM-encoded public key used to sign system reports with the local software key",
    type_: MetricFamilyType::String,
    generate: Some(public_key_generate),
}];

fn vl_method_list_metrics(
    _: &mut (),
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_list(FAMILIES, link, parameters, &mut ())
}

fn vl_method_describe_metrics(
    _: &mut (),
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    metrics_method_describe(FAMILIES, link, parameters)
}

fn vl_server() -> Result<i32> {
    dlopen_libcrypto(LOG_ERR)?;
    let vs: Server<()> = varlink_server_new(ServerFlags::empty());
    vs.add_interface_many(&[
        &VL_INTERFACE_IO_SYSTEMD_REPORT_SIGNER,
        &VL_INTERFACE_IO_SYSTEMD_METRICS,
    ])
    .map_err(|e| log_error_errno!(e, "Failed to add Varlink interfaces"))?;
    vs.bind_method_many(&[
        ("io.systemd.Report.Signer.Sign", vl_method_sign),
        ("io.systemd.Metrics.List", vl_method_list_metrics),
        ("io.systemd.Metrics.Describe", vl_method_describe_metrics),
    ])
    .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    vs.loop_auto(&mut ())
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))?;
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if varlink_service::parse_argv(&CLI, argv)? {
        vl_server()
    } else {
        Ok(0)
    }
}

fn main() -> ExitCode {
    main_function(run)
}
