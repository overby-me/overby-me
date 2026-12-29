//! Measurements into PCRs by userspace, and the log of them.

use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

use sd_basic::env_util::secure_getenv;
use sd_basic::id128::sd_id128_get_boot;
use sd_basic::io_util::loop_write;
use sd_basic::lock_util::{LockType, lock_generic};
use sd_basic::mkdir::mkdir_parents;
use sd_basic::stat_util::fd_verify_regular;
use sd_basic::sync_util::fsync_full;
use sd_basic::time::now;
use sd_basic::{Errno, Result, log_debug_errno, log_debug_errno_field};
use sd_varlink::json::{self, Builder, FormatFlags, Value};

use super::*;
use crate::log_debug_synthetic;
use crate::tss::esys::Tr;
use crate::tss::hash::{hash, hmac};
use crate::tss::*;

sd_basic::string_table! {
    /// What was measured, "eventType" in the log.
    pub enum Tpm2UserspaceEventType {
        Phase = "phase",
        Filesystem = "filesystem",
        VolumeKey = "volume-key",
        MachineId = "machine-id",
        ProductId = "product-id",
        Keyslot = "keyslot",
        NvpcrInit = "nvpcr-init",
        NvpcrSeparator = "nvpcr-separator",
        DmVerity = "dm-verity",
        ImdsUserdata = "imds-userdata",
        OsSeparator = "os-separator",
        Login = "login",
    }
}

pub fn tpm2_userspace_log_path() -> String {
    secure_getenv("SYSTEMD_MEASURE_LOG_USERSPACE")
        .unwrap_or_else(|| "/run/log/systemd/tpm2-measure.log".into())
}

pub fn tpm2_firmware_log_path() -> String {
    secure_getenv("SYSTEMD_MEASURE_LOG_FIRMWARE")
        .unwrap_or_else(|| "/sys/kernel/security/tpm0/binary_bios_measurements".into())
}

/// Set on the log while a measurement is under way. Whoever locks a log that has it knows that a writer died between
/// the measurement and its record. tmpfs has no extended attributes for users, or this would be one.
const DIRTY_MARKER: u32 = libc::S_ISVTX;

/// Without the access of others, since whoever can open the file could lock it.
const LOG_MODE: u32 = 0o600;

/// The log, locked. Measurements are made even if this fails, hence there is no error, only a debug message.
pub(super) fn tpm2_userspace_log_open() -> Option<File> {
    let e = tpm2_userspace_log_path();
    let _ = mkdir_parents(&e, 0o755);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .mode(LOG_MODE)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NOFOLLOW)
        .open(&e)
        .map_err(|err| {
            log_debug_errno!(
                err,
                "Failed to open TPM log file '{e}' for writing, ignoring"
            )
        })
        .ok()?;
    lock_generic(file.as_fd(), LockType::Bsd, libc::LOCK_EX)
        .map_err(|err| log_debug_errno!(err, "Failed to lock TPM log file '{e}', ignoring"))
        .ok()?;
    fd_verify_regular(file.as_fd())
        .map_err(|err| log_debug_errno!(err, "TPM log file '{e}' is not regular, ignoring"))
        .ok()?;
    Some(file)
}

/// Marks the log before a measurement. If it returns false an earlier writer left it incomplete: the marker must stay
/// then, so that this remains visible.
pub(super) fn tpm2_userspace_log_dirty(log: Option<&File>) -> bool {
    let Some(log) = log else { return true };
    let mark = || {
        let st = log
            .metadata()
            .map_err(|e| log_debug_errno!(e, "Failed to fstat TPM log file, ignoring"))?;
        if st.mode() & DIRTY_MARKER != 0 {
            return Err(log_debug_synthetic!(
                Errno::ESTALE,
                "TPM log file aborted, ignoring."
            ));
        }
        log.set_permissions(PermissionsExt::from_mode(LOG_MODE | DIRTY_MARKER))
            .map_err(|e| log_debug_errno!(e, "Failed to chmod() TPM log file, ignoring"))
    };
    mark().is_ok()
}

/// `reset_marker` is what `tpm2_userspace_log_dirty()` returned.
pub(super) fn tpm2_userspace_log_clean(log: Option<&File>, reset_marker: bool) -> Result<()> {
    let Some(log) = log else { return Ok(()) };
    log.sync_all()
        .map_err(|e| log_debug_errno!(e, "Failed to sync JSON data"))?;
    if !reset_marker {
        return Ok(());
    }
    log.set_permissions(PermissionsExt::from_mode(LOG_MODE))
        .map_err(|e| log_debug_errno!(e, "Failed to chmod() TPM log file, ignoring"))?;
    fsync_full(log.as_fd()).map_err(|e| log_debug_errno!(e, "Failed to sync JSON log"))
}

/// Where a measurement went.
pub(super) enum MeasuredRegister<'a> {
    Pcr(u32),
    NvPcr {
        nv_index: TPM2_HANDLE,
        name: &'a str,
    },
}

/// Appends a record. The format is that of the TCG's Canonical Event Log in JSON, except that
/// - there is no "recnum", since to know it one had to read all logs up to here, including the one of the firmware.
/// - it is a sequence of texts (RFC 7464, `jq --seq`) instead of an array, so that we only ever append.
#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
pub(super) fn tpm2_userspace_log(
    log: Option<&File>,
    register: &MeasuredRegister<'_>,
    values: &[TpmtHa],
    event_type: Option<Tpm2UserspaceEventType>,
    description: Option<&str>,
    reset_marker: bool,
) -> Result<()> {
    assert!(!values.is_empty(), "nothing was measured");
    let Some(mut log) = log else { return Ok(()) };

    let digests: Vec<Value> = values
        .iter()
        .map(|v| {
            Builder::new()
                .string("hashAlg", tpm2_hash_alg_to_string(v.hash_alg))
                .hex("digest", &v.digest)
                .build()
        })
        .collect();
    let boot_id =
        sd_id128_get_boot().map_err(|e| log_debug_errno!(e, "Failed to acquire boot ID"))?;

    let mut content = Builder::new();
    let record = match register {
        MeasuredRegister::Pcr(pcr) => Builder::new().unsigned("pcr", *pcr),
        MeasuredRegister::NvPcr { nv_index, name } => {
            content = content.string("nvIndexName", *name);
            Builder::new().unsigned("nv_index", *nv_index)
        }
    };
    let content = content
        .non_null("string", description)
        .id128("bootId", &boot_id.bytes)
        .unsigned("timestamp", now(libc::CLOCK_BOOTTIME))
        .non_null("eventType", event_type.map(Tpm2UserspaceEventType::as_str));
    let record = record
        .pair("digests", digests)
        .string("content_type", "systemd")
        .pair("content", content)
        .build();

    let f = json::format(&record, FormatFlags::SEQ)
        .map_err(|e| log_debug_errno!(e, "Failed to format JSON"))?;
    log.seek(SeekFrom::End(0))
        .map_err(|e| log_debug_errno!(e, "Failed to seek to end of JSON log"))?;
    loop_write(log.as_fd(), &f)
        .map_err(|e| log_debug_errno!(e, "Failed to write JSON data to log"))?;
    tpm2_userspace_log_clean(Some(log), reset_marker)
}

/// What gets measured: the hash of the data, or if there is a secret an HMAC with it as key. That way the TPM, which
/// others can listen to on its bus, never sees the plain hash of a secret, which may be used for something else.
pub(super) fn measured_digest(alg: TPM2_ALG_ID, data: &[u8], secret: &[u8]) -> Option<Vec<u8>> {
    if secret.is_empty() {
        hash(alg, &[data])
    } else {
        hmac(alg, secret, &[data])
    }
}

/// Measures `data` into a PCR of all `banks` and logs it.
pub fn tpm2_pcr_extend_bytes(
    c: &Tpm2Context,
    banks: &[String],
    pcr_index: u32,
    data: &[u8],
    secret: &[u8],
    event_type: Option<Tpm2UserspaceEventType>,
    description: Option<&str>,
) -> Result<()> {
    if pcr_index >= TPM2_PCRS_MAX {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Can't measure into unsupported PCR {pcr_index}, refusing."
        ));
    }
    if banks.is_empty() {
        return Ok(());
    }
    if banks.len() > TPM2_NUM_PCR_BANKS {
        return Err(log_debug_synthetic!(
            Errno::E2BIG,
            "Too many banks selected."
        ));
    }
    let mut values = Vec::new();
    for bank in banks {
        let hash_alg = tpm2_hash_alg_from_string(bank).inspect_err(|e| {
            log_debug_errno_field!(e, "Can't map hash name to TPM2.");
        })?;
        let digest = measured_digest(hash_alg, data, secret).ok_or_else(|| {
            log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to hash data to measure.")
        })?;
        values.push(TpmtHa { hash_alg, digest });
    }

    // Before the measurement, so that nobody else gets in between it and its record.
    let log = tpm2_userspace_log_open();
    let reset_marker = tpm2_userspace_log_dirty(log.as_ref());

    c.esys()
        .pcr_extend(pcr_index, [Some(&Tr::password()), None, None], &values)
        .map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to measure into PCR {pcr_index}: {rc}"
            )
        })?;

    let register = MeasuredRegister::Pcr(pcr_index);
    let _ = tpm2_userspace_log(
        log.as_ref(),
        &register,
        &values,
        event_type,
        description,
        reset_marker,
    );
    Ok(())
}
